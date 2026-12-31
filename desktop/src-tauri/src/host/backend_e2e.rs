//! Real-backend main-path E2E: the actual `codesmith serve --http` binary
//! against a scripted loopback OpenAI-compatible model, driven through the
//! real bridge transport the way the vendored UI drives it.
//!
//! The lane is `#[ignore]`-gated because it needs a built backend binary —
//! run it with:
//!
//! ```sh
//! cargo build --locked -p codesmith-cli
//! cargo test --manifest-path desktop/src-tauri/Cargo.toml -- --ignored --skip real_configured_model
//! ```
//!
//! The `--skip` keeps the lane offline: the dropped test copies the user's
//! real provider config and spends one model turn (see its `#[ignore]`).
//!
//! The scripted model is an axum route answering `POST /v1/chat/completions`
//! with OpenAI streaming chunks from a FIFO script (one response per request,
//! the same content-distinguished posture as `crates/cli`'s wiremock E2E);
//! it can stream plain text or a structured `tool_calls` delta, and hold a
//! response to keep a turn running. Everything else — the engine loop, the
//! journal, approvals, the queue — is the real production code.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

use super::codesmith::CodesmithProcess;
use super::transport_tests::{next_frame, open_mux_stream, rpc};
use super::{HostState, SharedHost, bridge_router};

// === The scripted model ===

enum LlmAnswer {
    /// Plain assistant text, streamed as two content chunks.
    Text(&'static str),
    /// One structured tool call, streamed as a single tool_calls delta.
    ToolCall {
        name: &'static str,
        arguments: String,
    },
    /// Hold the response (keep the turn running) before answering with text.
    Held {
        hold: Duration,
        answer: &'static str,
    },
}

/// One scripted response, claimed by the request whose LAST user message
/// contains `trigger` (an empty trigger claims any request — the FIFO tail).
/// Content matching, not plain FIFO: an interrupted turn's request may never
/// reach the model, which would silently shift a FIFO script onto the wrong
/// turn.
struct ScriptedEntry {
    trigger: &'static str,
    answer: LlmAnswer,
}

#[derive(Clone, Default)]
struct LlmScript {
    entries: Arc<StdMutex<Vec<ScriptedEntry>>>,
}

/// The last user-role message content of one chat/completions body.
fn last_user_message(body: &Value) -> String {
    body.get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages
                .iter()
                .rev()
                .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
                .and_then(|message| message.get("content"))
                .map(|content| content.to_string())
        })
        .unwrap_or_default()
}

impl LlmScript {
    /// Claim the answer for one request body; `None` when nothing matches.
    fn claim(&self, body: &Value) -> Option<LlmAnswer> {
        let last_user = last_user_message(body);
        let mut entries = self.entries.lock().unwrap();
        let index = entries
            .iter()
            .position(|entry| entry.trigger.is_empty() || last_user.contains(entry.trigger))?;
        Some(entries.remove(index).answer)
    }
}

/// The OpenAI streaming body for one scripted answer.
fn sse_body(answer: &LlmAnswer) -> String {
    let chunk = |delta: Value, finish: Option<&str>| {
        json!({
            "id": "chatcmpl-e2e",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "e2e-model",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        })
        .to_string()
    };
    let mut body = String::new();
    match answer {
        LlmAnswer::Text(text) => {
            let text = *text;
            let split = text.len() / 2;
            let (head, tail) = text.split_at(split);
            for piece in [head, tail] {
                body.push_str(&format!(
                    "data: {}\n\n",
                    chunk(json!({ "role": "assistant", "content": piece }), None)
                ));
            }
            body.push_str(&format!("data: {}\n\n", chunk(json!({}), Some("stop"))));
        }
        LlmAnswer::ToolCall { name, arguments } => {
            body.push_str(&format!(
                "data: {}\n\n",
                chunk(
                    json!({ "tool_calls": [{
                        "index": 0,
                        "id": "call_e2e",
                        "type": "function",
                        "function": { "name": name, "arguments": arguments },
                    }]}),
                    None,
                )
            ));
            body.push_str(&format!(
                "data: {}\n\n",
                chunk(json!({}), Some("tool_calls"))
            ));
        }
        LlmAnswer::Held { answer, .. } => {
            body.push_str(&sse_body(&LlmAnswer::Text(answer)));
        }
    }
    body.push_str("data: [DONE]\n\n");
    body
}

async fn llm_completions(State(script): State<LlmScript>, body: axum::body::Bytes) -> Response {
    let parsed: Result<Value, _> = serde_json::from_slice(&body);
    let Some(answer) = parsed.ok().and_then(|body| script.claim(&body)) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "script exhausted: no answer matches this request",
        )
            .into_response();
    };
    if let LlmAnswer::Held { hold, .. } = &answer {
        tokio::time::sleep(*hold).await;
    }
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/event-stream"),
        )],
        sse_body(&answer),
    )
        .into_response()
}

// === The environment guard ===

/// Process-global env for one real-backend test (the spawned backend
/// inherits it). Holds the shared TEST_HOME lock for its whole life, the
/// same discipline the dispatch and transport tests use.
struct BackendEnv {
    _guard: std::sync::MutexGuard<'static, ()>,
    home: PathBuf,
    vars: Vec<(&'static str, Option<String>)>,
}

impl Drop for BackendEnv {
    fn drop(&mut self) {
        for (name, previous) in self.vars.drain(..) {
            match previous {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn set_var(name: &'static str, vars: &mut Vec<(&'static str, Option<String>)>, value: &str) {
    vars.push((name, std::env::var(name).ok()));
    std::env::set_var(name, value);
}

// === The harness ===

fn codesmith_binary() -> PathBuf {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/codesmith");
    assert!(
        path.is_file(),
        "the real-backend E2E lane needs {} — build it first: cargo build --locked -p codesmith-cli",
        path.display()
    );
    path
}

/// One scripted model + one real `codesmith serve --http` child + one real
/// bridge on ephemeral ports.
// The env lock is a std guard held across the stack's awaits BY DESIGN: the
// process-global env it protects is set for the whole test (the child
// inherits it), exactly like the dispatch tests' TestHome.
#[allow(clippy::await_holding_lock)]
async fn real_stack(
    tag: &str,
    entries: Vec<(&'static str, LlmAnswer)>,
) -> (
    BackendEnv,
    reqwest::Client,
    String,
    Arc<LlmScript>,
    PathBuf,
    CodesmithProcess,
) {
    let guard = super::tests::TEST_HOME_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let home = std::env::temp_dir().join(format!(
        "cds-backend-e2e-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&home).expect("backend home");
    let workspace = home.join("ws");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let mut vars = Vec::new();
    let home_str = home.to_string_lossy().to_string();
    let config_path = home.join("config.toml").to_string_lossy().to_string();
    set_var("CODESMITH_HOME", &mut vars, &home_str);
    set_var("CODESMITH_CONFIG_PATH", &mut vars, &config_path);

    let script = Arc::new(LlmScript::default());
    for (trigger, answer) in entries {
        script
            .entries
            .lock()
            .unwrap()
            .push(ScriptedEntry { trigger, answer });
    }
    let llm_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("llm bind");
    let llm_addr = llm_listener.local_addr().expect("llm addr");
    let llm_app = Router::new()
        .route("/v1/chat/completions", post(llm_completions))
        .with_state((*script).clone());
    tokio::spawn(async move {
        let _ = axum::serve(llm_listener, llm_app).await;
    });

    std::fs::write(
        home.join("config.toml"),
        format!(
            "provider = \"openai\"\n\n[providers.openai]\nbase_url = \"http://{llm_addr}/v1\"\nmodel = \"e2e-model\"\napi_key = \"e2e-key\"\n"
        ),
    )
    .expect("config.toml");

    let env = BackendEnv {
        _guard: guard,
        home,
        vars,
    };
    let process = CodesmithProcess::spawn(Some(&codesmith_binary()))
        .await
        .expect("spawn real backend");
    let host = bridge_host_for(&process, workspace.clone());
    let base = serve_bridge_on(host).await;

    (
        env,
        reqwest::Client::new(),
        base,
        script,
        workspace,
        process,
    )
}

/// A bridge host over an already-running backend (test shape: no app handle,
/// no live sinks — the registries start empty).
fn bridge_host_for(process: &CodesmithProcess, cwd: PathBuf) -> SharedHost {
    Arc::new(HostState {
        backend: CodesmithProcess::for_test(process.base_url.clone(), process.token.clone()),
        app_handle: None,
        cwd,
        event_sinks: Default::default(),
        live_sinks: Default::default(),
        pending_inputs: Default::default(),
        projection_clock: Default::default(),
        model_choices: Default::default(),
        session_states: Default::default(),
        waterfall_watchers: Default::default(),
        uploads: Default::default(),
        reference_index: Default::default(),
        plan_handoffs: Default::default(),
        plan_return_modes: Default::default(),
        workspace_lock: Default::default(),
        goal_overlays: Default::default(),
        goal_overlays_loaded: Default::default(),
        terminals: Default::default(),
    })
}

/// Bind the bridge router to an ephemeral port; returns its base URL.
async fn serve_bridge_on(host: SharedHost) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bridge bind");
    let addr = listener.local_addr().expect("bridge addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, bridge_router(host)).await;
    });
    format!("http://{addr}")
}

// === Shared drivers ===

/// GET one runtime path with the backend's bearer token.
async fn runtime_get(client: &reqwest::Client, process: &CodesmithProcess, path: &str) -> Value {
    let response = client
        .get(format!("{}{path}", process.base_url))
        .bearer_auth(&process.token)
        .send()
        .await
        .expect("runtime request");
    assert!(
        response.status().is_success(),
        "GET {path} -> {}",
        response.status()
    );
    response.json().await.expect("runtime json")
}

/// POST one runtime path with the backend's bearer token.
async fn runtime_post(
    client: &reqwest::Client,
    process: &CodesmithProcess,
    path: &str,
    body: Value,
) -> reqwest::Response {
    client
        .post(format!("{}{path}", process.base_url))
        .bearer_auth(&process.token)
        .json(&body)
        .send()
        .await
        .expect("runtime request")
}

/// Wait until every turn of the thread has settled (turns are oldest-first,
/// so `/turns/0` alone would miss a running second turn; or panic past
/// `secs`).
async fn wait_settled(
    client: &reqwest::Client,
    process: &CodesmithProcess,
    thread: &str,
    secs: u64,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let detail = runtime_get(client, process, &format!("/v1/threads/{thread}")).await;
        let busy = detail
            .get("turns")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|turn| {
                matches!(
                    turn.get("status").and_then(Value::as_str),
                    Some("in_progress") | Some("queued") | Some("interrupting")
                )
            });
        if !busy {
            return detail;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "turn of {thread} did not settle in {secs}s"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Create a session in the stack's workspace through the bridge.
async fn create_session(client: &reqwest::Client, base: &str, workspace: &Path) -> String {
    let value = rpc(
        client,
        base,
        "session/create",
        json!({ "request": { "cwd": workspace.to_string_lossy() } }),
    )
    .await;
    assert_eq!(value["ok"], json!(true), "session/create: {value}");
    value["value"]["sessionId"].as_str().unwrap().to_string()
}

/// Send a plain text prompt through the bridge.
async fn send_prompt(client: &reqwest::Client, base: &str, session: &str, text: &str) {
    let value = rpc(
        client,
        base,
        "session/prompt",
        json!({ "request": { "sessionId": session, "content": [{ "type": "text", "text": text }] } }),
    )
    .await;
    assert_eq!(value["ok"], json!(true), "session/prompt: {value}");
}

// === C1: a chat turn settles and replays identically across a bridge restart ===

#[tokio::test]
#[ignore = "needs target/debug/codesmith — cargo build --locked -p codesmith-cli, then run with --ignored"]
async fn chat_turn_settles_and_replays_identically_across_a_bridge_restart() {
    let (env, client, base, _script, workspace, process) = real_stack(
        "c1",
        vec![("", LlmAnswer::Text("hello from the scripted model"))],
    )
    .await;
    let session = create_session(&client, &base, &workspace).await;
    send_prompt(&client, &base, &session, "say the thing").await;

    let mut detail = wait_settled(&client, &process, &session, 30).await;
    assert_eq!(
        detail.pointer("/turns/0/status"),
        Some(&json!("completed")),
        "turn status: {detail}"
    );

    // The settled turn's usage reached the saved session's ledger. The
    // write-back runs after `save_turn` stamped the status, so poll briefly;
    // the detail is then projected from the transcript — the turn carries no
    // `usage` of its own, the ledger alongside carries the sample — and the
    // bridge's whole-log `tokenUsage` projection sums that ledger.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while detail["turn_usages"]
        .as_array()
        .is_none_or(|ledger| ledger.is_empty())
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the write-back did not reach the session ledger: {detail}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        detail = runtime_get(&client, &process, &format!("/v1/threads/{session}")).await;
    }
    assert!(
        detail.pointer("/turns/0/usage").is_none(),
        "a session-projected turn carries no usage: {detail}"
    );
    let sample = detail["turn_usages"][0].clone();
    let projections = rpc(
        &client,
        &base,
        "session/projections",
        json!({ "sessionId": session }),
    )
    .await;
    let usage = &projections["value"]["values"]["tokenUsage"];
    let count = |key: &str| sample[key].as_u64().unwrap_or(0);
    let hit = count("prompt_cache_hit_tokens");
    let uncached = sample["prompt_cache_miss_tokens"]
        .as_u64()
        .unwrap_or_else(|| count("input_tokens").saturating_sub(hit));
    assert_eq!(
        usage,
        &json!({
            "uncachedInputTokens": uncached,
            "outputTokens": count("output_tokens"),
            "cacheReadTokens": hit,
            "cacheWriteTokens": 0,
        }),
        "the usage pill reads the session ledger: {projections}"
    );

    // The replayed journal carries the scripted answer verbatim.
    let page = rpc(
        &client,
        &base,
        "session/page",
        json!({ "request": { "address": { "sessionId": session } } }),
    )
    .await;
    assert_eq!(page["ok"], json!(true), "page: {page}");
    let records = serde_json::to_string(&page["value"]["records"]).unwrap();
    assert!(
        records.contains("hello from the scripted model"),
        "replay records must carry the answer: {records}"
    );

    // A brand-new host over the same runtime (a bridge restart) replays the
    // byte-identical journal.
    let restarted = serve_bridge_on(bridge_host_for(&process, workspace.clone())).await;
    let page2 = rpc(
        &client,
        &restarted,
        "session/page",
        json!({ "request": { "address": { "sessionId": session } } }),
    )
    .await;
    assert_eq!(
        page2["value"]["records"], page["value"]["records"],
        "a bridge restart must replay the identical journal"
    );

    // Compaction keeps the session pageable through the bridge.
    let compact = runtime_post(
        &client,
        &process,
        &format!("/v1/threads/{session}/compact"),
        json!({}),
    )
    .await;
    assert!(
        compact.status().is_success(),
        "compact -> {}",
        compact.status()
    );
    let after = rpc(
        &client,
        &restarted,
        "session/page",
        json!({ "request": { "address": { "sessionId": session } } }),
    )
    .await;
    assert_eq!(after["ok"], json!(true), "page after compact: {after}");
    drop(env);
}

/// Drive one approval round with `decision` against a scripted write_file
/// call to a path outside the workspace; both open clients must see the
/// waterfall and its cancel. The tool round is followed by a plain answer
/// (the engine's continuation request).
///
/// Under the default `workspace-write` preset an in-workspace `write_file`
/// runs unprompted — the REPL's standing rule, extended to runtime-API
/// threads in 72ba1c0d — so the round targets a sibling of `ws` under the
/// test's own home, which the gate still asks about. The assertions are the
/// ones they were: an allowed write lands, a denied one leaves no file.
async fn approval_round(
    env_tag: &str,
    decision: &str,
    file: &str,
    expect_written: bool,
) -> CodesmithProcess {
    let (env, client, base, _script, workspace, process) = real_stack(
        env_tag,
        vec![
            (
                "写文件",
                LlmAnswer::ToolCall {
                    name: "write_file",
                    arguments: format!(
                        "{{\"path\":\"../outside/{file}\",\"content\":\"approved bytes\\n\"}}"
                    ),
                },
            ),
            ("", LlmAnswer::Text("the tool round is settled")),
        ],
    )
    .await;
    let session = create_session(&client, &base, &workspace).await;
    let outside = workspace
        .parent()
        .expect("the workspace has a parent")
        .join("outside");
    std::fs::create_dir_all(&outside).expect("outside dir");

    // Two clients hold $events streams open.
    let mut watcher_a = open_mux_stream(&base, "a", "$events", json!({ "args": {} })).await;
    let ready_a = next_frame(&mut watcher_a).await;
    let client_a = ready_a["value"]["clientId"].as_str().unwrap().to_string();
    let mut watcher_b = open_mux_stream(&base, "b", "$events", json!({ "args": {} })).await;
    let ready_b = next_frame(&mut watcher_b).await;
    let _client_b = ready_b["value"]["clientId"].as_str().unwrap().to_string();

    send_prompt(&client, &base, &session, "写文件").await;

    // Both clients see the waterfall.
    let mut event_id = String::new();
    for watcher in [&mut watcher_a, &mut watcher_b] {
        loop {
            let frame = next_frame(watcher).await;
            if frame["value"]["type"] == json!("waterfall") {
                assert_eq!(frame["value"]["request"]["toolName"], json!("write_file"));
                assert_eq!(frame["value"]["agentId"], json!(session));
                event_id = frame["value"]["eventId"].as_str().unwrap().to_string();
                break;
            }
        }
    }

    // Client A answers; both cards retire.
    let answered = rpc(
        &client,
        &base,
        "$events/result",
        json!({
            "clientId": client_a,
            "eventId": event_id,
            "outcome": { "kind": "result", "value": decision },
        }),
    )
    .await;
    assert_eq!(answered["value"]["delivered"], json!(true), "{answered}");
    for watcher in [&mut watcher_a, &mut watcher_b] {
        loop {
            let frame = next_frame(watcher).await;
            if frame["value"]["type"] == json!("cancel") {
                assert_eq!(frame["value"]["eventId"], json!(event_id));
                break;
            }
        }
    }

    let detail = wait_settled(&client, &process, &session, 30).await;
    assert_eq!(detail.pointer("/turns/0/status"), Some(&json!("completed")));

    let target = outside.join(file);
    let written = std::fs::read_to_string(&target).unwrap_or_default();
    if expect_written {
        assert_eq!(written, "approved bytes\n", "the allowed write must land");
    } else {
        assert!(
            !target.is_file(),
            "the denied write must leave no file"
        );
    }
    drop(env);
    process
}

#[tokio::test]
#[ignore = "needs target/debug/codesmith — cargo build --locked -p codesmith-cli, then run with --ignored"]
async fn approval_allow_writes_the_file_and_retires_every_card() {
    let _ = approval_round("c2", "allowed-once", "out-allow.txt", true).await;
}

#[tokio::test]
#[ignore = "needs target/debug/codesmith — cargo build --locked -p codesmith-cli, then run with --ignored"]
async fn approval_deny_leaves_the_file_unwritten() {
    let _ = approval_round("c3", "rejected", "out-deny.txt", false).await;
}

// === C4: a queued prompt parks behind a running turn and runs after interrupt ===

#[tokio::test]
#[ignore = "needs target/debug/codesmith — cargo build --locked -p codesmith-cli, then run with --ignored"]
async fn queued_prompt_parks_and_runs_after_the_running_turn_ends() {
    // Trigger order matters: the drained queue item's request folds BOTH
    // prompts into one user message (history + queue drain), so the
    // second-turn trigger must be scanned before the first's.
    let (env, client, base, _script, workspace, process) = real_stack(
        "c4",
        vec![
            ("bravo-unique", LlmAnswer::Text("second turn answer")),
            (
                "alpha-unique",
                LlmAnswer::Held {
                    hold: Duration::from_secs(4),
                    answer: "first turn answer",
                },
            ),
        ],
    )
    .await;
    let session = create_session(&client, &base, &workspace).await;

    // Turn one starts and holds (the scripted model sleeps).
    send_prompt(&client, &base, &session, "alpha-unique first").await;
    // The second prompt parks on the queue.
    send_prompt(&client, &base, &session, "bravo-unique second").await;
    let mut parked = false;
    for _ in 0..50 {
        let detail = runtime_get(&client, &process, &format!("/v1/threads/{session}")).await;
        if detail["queue"].as_array().is_some_and(|q| q.len() == 1) {
            parked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(parked, "the second prompt must park on the queue");

    // Interrupt the held turn; the queued prompt then runs to completion.
    let cancelled = rpc(
        &client,
        &base,
        "session/cancel",
        json!({ "sessionId": session }),
    )
    .await;
    assert_eq!(cancelled["ok"], json!(true), "cancel: {cancelled}");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let detail = runtime_get(&client, &process, &format!("/v1/threads/{session}")).await;
        let turns = detail["turns"].as_array().cloned().unwrap_or_default();
        let last_settled = turns
            .last()
            .and_then(|turn| turn.get("status"))
            .and_then(Value::as_str)
            .map(|status| !matches!(status, "in_progress" | "queued" | "interrupting"))
            .unwrap_or(false);
        let queue_empty = detail["queue"].as_array().is_none_or(|q| q.is_empty());
        if turns.len() >= 2 && last_settled && queue_empty {
            let journal = serde_json::to_string(&detail).unwrap();
            assert!(
                journal.contains("second turn answer"),
                "the queued prompt's answer must be journaled: {journal}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "queued turn did not settle: {detail}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    drop(env);
}

// === C5: the sidebar row is titled the moment the turn starts ===

/// Found in the desktop: a new task's row read "untitled" for as long as its
/// first turn ran — the title projection was refreshed only when a turn
/// settled. The refresh now rides `turn.started` too: the runtime files the
/// turn (its input summary, the user item) before it emits the event, so the
/// title the follow stream pushes is the prompt itself, while the scripted
/// model still holds the turn open.
#[tokio::test]
#[ignore = "needs target/debug/codesmith — cargo build --locked -p codesmith-cli, then run with --ignored"]
async fn a_followed_session_is_titled_as_soon_as_its_turn_starts() {
    let (env, client, base, _script, workspace, process) = real_stack(
        "c5",
        vec![(
            "alpha-unique",
            LlmAnswer::Held {
                hold: Duration::from_secs(6),
                answer: "first turn answer",
            },
        )],
    )
    .await;
    let session = create_session(&client, &base, &workspace).await;

    // The sidebar's control stream, then the session's own follow stream —
    // what the client opens for the session it shows.
    let mut control =
        open_mux_stream(&base, "control", "session/control", json!({ "args": {} })).await;
    let baseline = next_frame(&mut control).await;
    assert_eq!(baseline["value"]["type"], json!("baseline"), "{baseline}");
    let mut follow = open_mux_stream(
        &base,
        "follow",
        "session/follow",
        json!({ "args": { "request": { "address": { "sessionId": session } } } }),
    )
    .await;
    let snapshot = next_frame(&mut follow).await;
    assert_eq!(snapshot["value"]["type"], json!("snapshot"), "{snapshot}");

    send_prompt(&client, &base, &session, "alpha-unique first").await;

    // Well inside the hold: the title change reaches the control stream
    // before any settled-turn refresh could.
    let titled = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let frame = next_frame(&mut control).await;
            let value = &frame["value"];
            if value["type"] != json!("projection") || value["sessionId"] != json!(session) {
                continue;
            }
            if let Some(title) = value["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|change| change["key"] == json!("title"))
            {
                break title["val"].clone();
            }
        }
    })
    .await;
    let title = titled.expect("the title must land while the turn is still held");
    assert_eq!(title, json!("alpha-unique first"), "{title}");

    // …and the turn is indeed still running: this is the start's refresh,
    // not the settled turn's.
    let detail = runtime_get(&client, &process, &format!("/v1/threads/{session}")).await;
    assert_eq!(
        detail.pointer("/turns/0/status"),
        Some(&json!("in_progress")),
        "the title must land before the turn settles: {detail}"
    );
    drop(env);
}

// === C-real: the user's actual configured model, one turn ===

/// One real chat turn over the user's real provider config (network +
/// credentials; costs one model call). The config file is copied into an
/// isolated temp home — the copy carries the inline key, lives only for the
/// test's duration, and is deleted on drop.
#[tokio::test]
#[ignore = "network + the real provider config under ~/.codesmith (costs one model turn)"]
#[allow(clippy::await_holding_lock)]
async fn real_configured_model_answers_one_turn_through_the_bridge() {
    let user_config = dirs::home_dir()
        .expect("home")
        .join(".codesmith/config.toml");
    assert!(
        user_config.is_file(),
        "no real provider config at {} — configure one first (codesmith config)",
        user_config.display()
    );
    let config = std::fs::read_to_string(&user_config).expect("read config");
    assert!(
        config.contains("base_url"),
        "the real config has no provider base_url to exercise"
    );

    let guard = super::tests::TEST_HOME_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let home = std::env::temp_dir().join(format!(
        "cds-backend-real-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&home).expect("backend home");
    let workspace = home.join("ws");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(home.join("config.toml"), &config).expect("config copy");
    let mut vars = Vec::new();
    let home_str = home.to_string_lossy().to_string();
    let config_path = home.join("config.toml").to_string_lossy().to_string();
    set_var("CODESMITH_HOME", &mut vars, &home_str);
    set_var("CODESMITH_CONFIG_PATH", &mut vars, &config_path);
    let env = BackendEnv {
        _guard: guard,
        home,
        vars,
    };

    let process = CodesmithProcess::spawn(Some(&codesmith_binary()))
        .await
        .expect("spawn real backend");
    let base = serve_bridge_on(bridge_host_for(&process, workspace.clone())).await;
    let client = reqwest::Client::new();

    let session = create_session(&client, &base, &workspace).await;
    send_prompt(&client, &base, &session, "只回复两个字：pong").await;

    // A real model call: generous budget, settle is settle.
    let detail = wait_settled(&client, &process, &session, 180).await;
    assert_eq!(
        detail.pointer("/turns/0/status"),
        Some(&json!("completed")),
        "real-model turn status: {}",
        serde_json::to_string_pretty(&detail).unwrap()
    );

    // The turn's durable journal carries a non-empty real answer, and the
    // bridge replays it.
    let answered = detail["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item.get("kind").and_then(Value::as_str) == Some("agent_message"))
        .any(|item| {
            item.get("summary")
                .and_then(Value::as_str)
                .is_some_and(|summary| !summary.trim().is_empty())
        });
    assert!(answered, "the real model left no answer: {detail}");
    let page = rpc(
        &client,
        &base,
        "session/page",
        json!({ "request": { "address": { "sessionId": session } } }),
    )
    .await;
    assert_eq!(page["ok"], json!(true), "page: {page}");
    assert!(
        page["value"]["records"]
            .as_array()
            .is_some_and(|r| !r.is_empty()),
        "the bridge replay must be non-empty: {page}"
    );
    drop(env);
}

// === C5: /compact through the bridge compresses history, replay stays whole ===

#[tokio::test]
#[ignore = "needs target/debug/codesmith — cargo build --locked -p codesmith-cli, then run with --ignored"]
async fn compact_command_compresses_history_and_keeps_the_recent_journal() {
    // The third entry's empty trigger is the catch-all the compaction turn's
    // summary request claims (its last user message is the runtime's own
    // compaction prompt, not a topic keyword).
    let (env, client, base, _script, workspace, process) = real_stack(
        "c5",
        vec![
            (
                "first-topic",
                LlmAnswer::Text("first answer about the alpha topic"),
            ),
            (
                "second-topic",
                LlmAnswer::Text("second answer about the bravo topic"),
            ),
            (
                "",
                LlmAnswer::Text("compacted summary of the earlier turns"),
            ),
        ],
    )
    .await;
    let session = create_session(&client, &base, &workspace).await;
    send_prompt(&client, &base, &session, "tell me about first-topic").await;
    wait_settled(&client, &process, &session, 30).await;
    send_prompt(&client, &base, &session, "now second-topic").await;
    wait_settled(&client, &process, &session, 30).await;

    // The bridge's /compact command rides the runtime's compact route.
    let value = rpc(
        &client,
        &base,
        "commands/execute",
        json!({ "agentId": session, "line": "/compact" }),
    )
    .await;
    assert_eq!(value["ok"], json!(true), "compact: {value}");
    assert_eq!(
        value["value"]["result"]["kind"],
        json!("success"),
        "compact result: {value}"
    );

    // The compaction runs as an async turn: wait until every turn of the
    // thread is settled again, then replay.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let detail = loop {
        let detail = runtime_get(&client, &process, &format!("/v1/threads/{session}")).await;
        let busy = detail
            .get("turns")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|turn| {
                matches!(
                    turn.get("status").and_then(Value::as_str),
                    Some("in_progress") | Some("queued") | Some("interrupting")
                )
            });
        if !busy {
            break detail;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "compaction turn did not settle: {detail}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let turns = detail["turns"].as_array().cloned().unwrap_or_default();
    assert!(
        turns.len() >= 2,
        "the two chat turns must survive compaction: {turns:?}"
    );

    // After compaction the journal still replays whole through the bridge:
    // the most recent turn's answer stays reachable, the record stream is
    // non-empty, and a fresh host (bridge restart) sees the same journal.
    let page = rpc(
        &client,
        &base,
        "session/page",
        json!({ "request": { "address": { "sessionId": session } } }),
    )
    .await;
    assert_eq!(page["ok"], json!(true), "page after compact: {page}");
    let records = serde_json::to_string(&page["value"]["records"]).unwrap();
    assert!(
        records.contains("second answer about the bravo topic"),
        "the recent turn's answer must survive compaction: {records}"
    );
    let restarted = serve_bridge_on(bridge_host_for(&process, workspace.clone())).await;
    let page2 = rpc(
        &client,
        &restarted,
        "session/page",
        json!({ "request": { "address": { "sessionId": session } } }),
    )
    .await;
    assert_eq!(
        page2["value"]["records"], page["value"]["records"],
        "a bridge restart must replay the identical post-compaction journal"
    );
    drop(env);
}
