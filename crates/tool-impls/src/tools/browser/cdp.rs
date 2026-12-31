//! The DevTools-protocol client behind the `browser` tool.
//!
//! One Chromium per session namespace, launched by [`super::launch`] and
//! attached over its WebSocket debugging endpoint. A reader task routes
//! responses to their callers and forwards events; a writer task owns the
//! sink. Page-level commands go through a flattened session on a target this
//! module created (never a page the user owns — the profile is throwaway).
//!
//! The navigation gate: every document request the page makes is paused
//! (`Fetch` domain, `resourceType: Document`) and checked against the
//! session's network policy. `Allow` continues; `Deny` fails the request;
//! `Prompt` fails it too and names the URL, because a click's destination is
//! not part of an input the user approved — the model is told to `navigate`
//! to it explicitly, which prompts. An explicit `navigate` from the tool
//! marks its URL as the direct navigation, so the gate lets that one request
//! through after the tool's own policy check (the `web.run` contract).
//!
//! Known limitations: subresources (images, XHR, fonts) are neither gated nor
//! audit-logged; a redirect after the direct hit is gated as a new document,
//! so it needs its own approval when the policy would prompt; a page that
//! opens a JavaScript dialog blocks script evaluation until the model
//! answers it through `handle_dialog`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use codesmith_agent_runtime::network_policy::{Decision, NetworkPolicyDecider, host_from_url};

use super::keys;
use super::launch::{self, Launched};
use super::snapshot::{
    EDITABLE_SCRIPT, FOCUS_SCRIPT, RESOLVE_SCRIPT, SNAPSHOT_SCRIPT, STATE_SCRIPT, Snapshot,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Load-event wait after a navigation (ZCode's budget); a slower page is
/// still usable, the next snapshot simply shows what has rendered.
const NAVIGATE_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Polls without a document change that end the post-action settle.
const SETTLE_QUIET_POLLS: u32 = 2;
const VIEWPORT_WIDTH: u64 = 1280;
const VIEWPORT_HEIGHT: u64 = 800;
const SCREENSHOT_MAX_EDGE: f64 = 4096.0;
const TOOL_POLICY_ID: &str = "browser";

/// A failed DevTools command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdpError {
    Timeout(String),
    Closed,
    Protocol(String),
    /// A JavaScript dialog is open; the page runs no script until it is answered.
    DialogOpen,
}

impl std::fmt::Display for CdpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout(method) => write!(
                f,
                "{method} did not answer within {} s",
                COMMAND_TIMEOUT.as_secs()
            ),
            Self::Closed => f.write_str("the browser connection closed"),
            Self::Protocol(message) => f.write_str(message),
            Self::DialogOpen => {
                f.write_str("a JavaScript dialog is open; answer it with action=dialog first")
            }
        }
    }
}

/// A document request the gate refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedNavigation {
    pub url: String,
    pub decision: Decision,
}

/// The navigation gate the reader task consults (see the module doc).
pub struct NavGate {
    decider: StdMutex<Option<NetworkPolicyDecider>>,
    /// The URL an explicit `navigate` is about to load; that request is the
    /// tool call's own, already checked.
    direct: StdMutex<Option<String>>,
    blocked: StdMutex<Option<BlockedNavigation>>,
}

impl NavGate {
    pub fn new(decider: Option<NetworkPolicyDecider>) -> Arc<Self> {
        Arc::new(Self {
            decider: StdMutex::new(decider),
            direct: StdMutex::new(None),
            blocked: StdMutex::new(None),
        })
    }

    /// The session's policy decider, refreshed on every tool call.
    pub fn set_decider(&self, decider: Option<NetworkPolicyDecider>) {
        *self.decider.lock().unwrap_or_else(|e| e.into_inner()) = decider;
    }

    pub fn set_direct(&self, url: &str) {
        *self.direct.lock().unwrap_or_else(|e| e.into_inner()) = Some(url_key(url));
    }

    pub fn clear_direct(&self) {
        *self.direct.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn take_blocked(&self) -> Option<BlockedNavigation> {
        self.blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// The decider's verdict for a host, evaluated off the runtime (it may
    /// resolve DNS). `None` when the session has no decider.
    pub async fn evaluate_host(&self, host: String) -> Option<Decision> {
        let decider = self
            .decider
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        tokio::task::spawn_blocking(move || decider.evaluate(&host, TOOL_POLICY_ID))
            .await
            .ok()
    }

    /// `Some(decision)` when the paused document request must be failed.
    async fn decide_paused(&self, url: &str) -> Option<Decision> {
        let key = url_key(url);
        {
            let mut direct = self.direct.lock().unwrap_or_else(|e| e.into_inner());
            if direct.as_deref() == Some(key.as_str()) {
                *direct = None;
                return None;
            }
        }
        let host = host_from_url(url)?;
        let decision = self.evaluate_host(host).await?;
        if decision == Decision::Allow {
            return None;
        }
        *self.blocked.lock().unwrap_or_else(|e| e.into_inner()) = Some(BlockedNavigation {
            url: url.to_string(),
            decision,
        });
        Some(decision)
    }
}

/// URLs compared by their parsed form (`https://example.com` and
/// `https://example.com/` are the same navigation).
fn url_key(url: &str) -> String {
    reqwest::Url::parse(url.trim())
        .map(|parsed| parsed.to_string())
        .unwrap_or_else(|_| url.trim().to_string())
}

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Value>>>>;

/// The WebSocket transport: one reader task, one writer task, callers await
/// their response by id; events land in a channel the `Browser` drains.
struct CdpClient {
    writer: mpsc::UnboundedSender<Message>,
    pending: Pending,
    next_id: Arc<AtomicU64>,
    events: mpsc::UnboundedReceiver<Value>,
    backlog: Vec<Value>,
    closed: bool,
}

impl CdpClient {
    async fn connect(url: &str, gate: Arc<NavGate>) -> Result<Self, String> {
        let (stream, _) = tokio_tungstenite::connect_async(url)
            .await
            .map_err(|err| format!("{url}: {err}"))?;
        let (mut sink, mut stream) = stream.split();
        let (writer, mut writer_rx) = mpsc::unbounded_channel::<Message>();
        tokio::spawn(async move {
            while let Some(message) = writer_rx.recv().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
        });
        let pending: Pending = Arc::default();
        let next_id = Arc::new(AtomicU64::new(1));
        let (events_tx, events) = mpsc::unbounded_channel::<Value>();
        {
            let pending = pending.clone();
            let next_id = next_id.clone();
            let pong_writer = writer.clone();
            tokio::spawn(async move {
                while let Some(Ok(message)) = stream.next().await {
                    match message {
                        Message::Text(text) => {
                            let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
                                continue;
                            };
                            if let Some(id) = value.get("id").and_then(Value::as_u64) {
                                let waiter = pending
                                    .lock()
                                    .ok()
                                    .and_then(|mut waiters| waiters.remove(&id));
                                if let Some(waiter) = waiter {
                                    let _ = waiter.send(value);
                                }
                                continue;
                            }
                            if value.get("method").and_then(Value::as_str)
                                == Some("Fetch.requestPaused")
                            {
                                let gate = gate.clone();
                                let writer = pong_writer.clone();
                                let next_id = next_id.clone();
                                tokio::spawn(async move {
                                    let params = &value["params"];
                                    let request_id = params["requestId"]
                                        .as_str()
                                        .unwrap_or_default()
                                        .to_string();
                                    let url = params["request"]["url"]
                                        .as_str()
                                        .unwrap_or_default()
                                        .to_string();
                                    let blocked = gate.decide_paused(&url).await.is_some();
                                    let (method, reply) = if blocked {
                                        (
                                            "Fetch.failRequest",
                                            json!({"requestId": request_id, "errorReason": "BlockedByClient"}),
                                        )
                                    } else {
                                        ("Fetch.continueRequest", json!({"requestId": request_id}))
                                    };
                                    let mut frame = json!({
                                        "id": next_id.fetch_add(1, Ordering::SeqCst),
                                        "method": method,
                                        "params": reply,
                                    });
                                    if let Some(session) = value.get("sessionId") {
                                        frame["sessionId"] = session.clone();
                                    }
                                    let _ = writer.send(Message::Text(frame.to_string().into()));
                                });
                                continue;
                            }
                            let _ = events_tx.send(value);
                        }
                        Message::Ping(payload) => {
                            let _ = pong_writer.send(Message::Pong(payload));
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                if let Ok(mut waiters) = pending.lock() {
                    for (_, waiter) in waiters.drain() {
                        let _ = waiter.send(Value::Null);
                    }
                }
            });
        }
        Ok(Self {
            writer,
            pending,
            next_id,
            events,
            backlog: Vec::new(),
            closed: false,
        })
    }

    /// Send a command and await its result. `session` scopes it to an
    /// attached page; `None` is the browser endpoint.
    async fn send(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, CdpError> {
        let (id, reply) = self.begin(session, method, params)?;
        match tokio::time::timeout(COMMAND_TIMEOUT, reply).await {
            Err(_) => {
                self.abandon(id);
                Err(CdpError::Timeout(method.to_string()))
            }
            Ok(outcome) => self.interpret(outcome, method),
        }
    }

    /// Send a command without awaiting it: the caller waits on the receiver
    /// (possibly racing a dialog event, see `Browser::during_page_work`).
    fn begin(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<(u64, oneshot::Receiver<Value>), CdpError> {
        if self.closed {
            return Err(CdpError::Closed);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (waiter, reply) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, waiter);
        let mut frame = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            frame["sessionId"] = json!(session);
        }
        if self
            .writer
            .send(Message::Text(frame.to_string().into()))
            .is_err()
        {
            self.closed = true;
            return Err(CdpError::Closed);
        }
        Ok((id, reply))
    }

    /// Give up on a sent command (its late reply is dropped).
    fn abandon(&mut self, id: u64) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    /// Interpret a reply: a dropped waiter or a null frame is a closed
    /// connection; an `error` object is a protocol error.
    fn interpret(
        &mut self,
        outcome: Result<Value, oneshot::error::RecvError>,
        method: &str,
    ) -> Result<Value, CdpError> {
        match outcome {
            Err(_) | Ok(Value::Null) => {
                self.closed = true;
                Err(CdpError::Closed)
            }
            Ok(value) => {
                if let Some(error) = value.get("error") {
                    let message = error["message"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| error.to_string());
                    return Err(CdpError::Protocol(format!("{method}: {message}")));
                }
                Ok(value.get("result").cloned().unwrap_or(Value::Null))
            }
        }
    }

    /// Move every event that has arrived into the backlog.
    fn pump(&mut self) {
        while let Ok(value) = self.events.try_recv() {
            self.backlog.push(value);
        }
    }

    /// Take every buffered event (after a pump).
    fn take_events(&mut self) -> Vec<Value> {
        self.pump();
        std::mem::take(&mut self.backlog)
    }

    /// Wait for any of `methods` on `session` (any session when `None`).
    /// The matched event stays in the backlog for the next `take_events`.
    async fn wait_event(
        &mut self,
        session: Option<&str>,
        methods: &[&str],
        timeout: Duration,
    ) -> Option<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump();
            let at = self.backlog.iter().position(|event| {
                event
                    .get("method")
                    .and_then(Value::as_str)
                    .is_some_and(|method| methods.contains(&method))
                    && session
                        .is_none_or(|s| event.get("sessionId").and_then(Value::as_str) == Some(s))
            });
            if let Some(at) = at {
                return Some(self.backlog[at].clone());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match tokio::time::timeout(remaining, self.events.recv()).await {
                Ok(Some(value)) => self.backlog.push(value),
                _ => return None,
            }
        }
    }
}

/// What a pointer action targets: a snapshot ref or viewport coordinates.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Ref(String),
    Point(f64, f64),
}

impl Target {
    pub fn describe(&self) -> String {
        match self {
            Self::Ref(reference) => format!("ref {reference}"),
            Self::Point(x, y) => format!("({x}, {y})"),
        }
    }
}

/// An open `alert` / `confirm` / `prompt` / `beforeunload` dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialog {
    pub kind: String,
    pub message: String,
    pub default_prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageState {
    pub url: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TabInfo {
    pub index: usize,
    pub url: String,
    pub title: String,
    pub current: bool,
    /// A blocking dialog is open on this tab: its page runs no script until
    /// the model selects it and answers with `action=dialog`.
    pub dialog: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screenshot {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
}

#[derive(Debug, Clone)]
struct Tab {
    target_id: String,
    session_id: String,
}

/// Whether a dialog opening mid-command counts as the command's failure
/// (`Fail`) or as delivered (`Delivered`: input events whose ack the
/// dialog holds until it is answered).
#[derive(Clone, Copy, PartialEq, Eq)]
enum DialogOutcome {
    Fail,
    Delivered,
}

/// One driven Chromium: the browser-level connection plus the tabs this
/// module attached to (the current tab receives the page commands).
pub struct Browser {
    client: CdpClient,
    tabs: Vec<Tab>,
    current: usize,
    launched: Launched,
    gate: Arc<NavGate>,
    /// Open dialogs by tab session. A background tab's dialog is kept too:
    /// its page is blocked from then on, and the model meets it the moment
    /// it selects that tab.
    dialogs: HashMap<String, Dialog>,
    nav_error: Option<String>,
    cleaned: bool,
}

impl Browser {
    /// Find a Chromium, launch it headless, attach, open the first tab.
    pub async fn launch(gate: Arc<NavGate>) -> Result<Self, String> {
        let exe = tokio::task::spawn_blocking(launch::find_executable)
            .await
            .map_err(|err| err.to_string())??;
        let launched = launch::launch(&exe).await?;
        let ws_url = format!(
            "ws://127.0.0.1:{}{}",
            launched.port, launched.browser_ws_path
        );
        let client = match CdpClient::connect(&ws_url, gate.clone()).await {
            Ok(client) => client,
            Err(err) => {
                let mut launched = launched;
                launched.process.kill().await;
                let _ =
                    tokio::time::timeout(Duration::from_secs(3), launched.process.exited()).await;
                return Err(format!(
                    "{} started but its DevTools endpoint refused the connection: {err}",
                    exe.display()
                ));
            }
        };
        let mut browser = Self {
            client,
            tabs: Vec::new(),
            current: 0,
            launched,
            gate,
            dialogs: HashMap::new(),
            nav_error: None,
            cleaned: false,
        };
        // Downloads are refused: a headless agent has no use for them and a
        // page must not plant files through one.
        let _ = browser
            .client
            .send(
                None,
                "Browser.setDownloadBehavior",
                json!({"behavior": "denied"}),
            )
            .await;
        browser
            .new_tab()
            .await
            .map_err(|err| format!("open the first tab: {err}"))?;
        tracing::debug!(
            target: "browser",
            pid = browser.launched.process.pid(),
            port = browser.launched.port,
            "headless Chromium attached"
        );
        Ok(browser)
    }

    pub fn gate(&self) -> Arc<NavGate> {
        self.gate.clone()
    }

    /// The current tab's open dialog, if any.
    pub fn dialog(&self) -> Option<Dialog> {
        self.dialogs.get(self.session()).cloned()
    }

    pub fn take_nav_error(&mut self) -> Option<String> {
        self.nav_error.take()
    }

    /// Whether the DevTools connection is gone (the next tool call relaunches).
    pub fn is_closed(&self) -> bool {
        self.client.closed
    }

    /// Chromium's stderr tail, for a failure diagnosis.
    pub fn stderr_tail(&self) -> String {
        self.launched.stderr_tail()
    }

    /// The browser process id.
    pub fn process_pid(&self) -> u32 {
        self.launched.process.pid()
    }

    /// Close Chromium and remove its profile.
    pub async fn shutdown(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            self.client.send(None, "Browser.close", json!({})),
        )
        .await;
        // `Browser.close` usually ends the process; otherwise the keeper is
        // asked to kill it (and it removes the profile either way).
        let mut process = self.launched.process.clone();
        if tokio::time::timeout(Duration::from_secs(3), process.exited())
            .await
            .is_err()
        {
            process.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(3), process.exited()).await;
        }
    }

    fn session(&self) -> &str {
        &self.tabs[self.current].session_id
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<Value, CdpError> {
        let session = self.session().to_string();
        self.client.send(Some(&session), method, params).await
    }

    /// Send a command the page's own script may block on a dialog. The reply
    /// is raced against the dialog event, so the caller learns about the
    /// dialog instead of waiting out the command timeout.
    async fn during_page_work(
        &mut self,
        method: &str,
        params: Value,
        on_dialog: DialogOutcome,
    ) -> Result<Value, CdpError> {
        let session = self.session().to_string();
        let (id, mut reply) = self.client.begin(Some(&session), method, params)?;
        let outcome = tokio::time::timeout(COMMAND_TIMEOUT, async {
            loop {
                tokio::select! {
                    outcome = &mut reply => break Some(outcome),
                    event = self.client.events.recv() => {
                        if let Some(event) = event {
                            self.absorb(event);
                        }
                        if self.dialog().is_some() {
                            return None;
                        }
                    }
                }
            }
        })
        .await;
        match outcome {
            Err(_) => {
                self.client.abandon(id);
                Err(CdpError::Timeout(method.to_string()))
            }
            Ok(None) => match on_dialog {
                DialogOutcome::Fail => Err(CdpError::DialogOpen),
                // The ack arrives once the dialog is answered; the late reply
                // is dropped. The event itself was dispatched.
                DialogOutcome::Delivered => {
                    self.client.abandon(id);
                    Ok(Value::Null)
                }
            },
            Ok(Some(outcome)) => self.client.interpret(outcome, method),
        }
    }

    /// Drain queued events into dialog state; everything else is discarded.
    pub fn pump(&mut self) {
        for event in self.client.take_events() {
            self.absorb(event);
        }
    }

    /// Track dialog state per tab from one event — every tab's, not only the
    /// current one: a dialog that opens in the background used to be dropped
    /// on arrival, and once that tab was selected every command waited out
    /// the timeout while `action=dialog` said none was open.
    fn absorb(&mut self, event: Value) {
        let Some(session) = event.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        match event.get("method").and_then(Value::as_str) {
            Some("Page.javascriptDialogOpening") => {
                let params = &event["params"];
                self.dialogs.insert(
                    session.to_string(),
                    Dialog {
                        kind: params["type"].as_str().unwrap_or("alert").to_string(),
                        message: params["message"].as_str().unwrap_or_default().to_string(),
                        default_prompt: params["defaultPrompt"].as_str().map(str::to_string),
                    },
                );
            }
            Some("Page.javascriptDialogClosed") => {
                self.dialogs.remove(session);
            }
            _ => {}
        }
    }

    /// Evaluate script in the current tab; the value comes back as JSON.
    pub async fn evaluate(&mut self, expression: &str) -> Result<Value, CdpError> {
        self.pump();
        if self.dialog().is_some() {
            return Err(CdpError::DialogOpen);
        }
        let result = self
            .during_page_work(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                    "userGesture": true,
                }),
                DialogOutcome::Fail,
            )
            .await?;
        if let Some(details) = result.get("exceptionDetails") {
            let description = details["exception"]["description"]
                .as_str()
                .or_else(|| details["text"].as_str())
                .unwrap_or("script exception");
            let first_line = description.lines().next().unwrap_or(description);
            return Err(CdpError::Protocol(first_line.to_string()));
        }
        Ok(result["result"]["value"].clone())
    }

    pub async fn page_state(&mut self) -> Result<PageState, CdpError> {
        let value = self.evaluate(STATE_SCRIPT).await?;
        Ok(PageState {
            url: value["url"].as_str().unwrap_or_default().to_string(),
            title: value["title"].as_str().unwrap_or_default().to_string(),
        })
    }

    pub async fn snapshot(&mut self) -> Result<Snapshot, CdpError> {
        let value = self.evaluate(SNAPSHOT_SCRIPT).await?;
        Snapshot::from_value(&value).map_err(CdpError::Protocol)
    }

    /// Load `url` in the current tab and wait for its load event (bounded).
    pub async fn navigate(&mut self, url: &str) -> Result<(), CdpError> {
        self.pump();
        if self.dialog().is_some() {
            return Err(CdpError::DialogOpen);
        }
        self.nav_error = None;
        self.gate.set_direct(url);
        let session = self.session().to_string();
        let result = match self
            .client
            .send(Some(&session), "Page.navigate", json!({"url": url}))
            .await
        {
            Ok(result) => result,
            Err(err) => {
                self.gate.clear_direct();
                return Err(err);
            }
        };
        if let Some(error) = result.get("errorText").and_then(Value::as_str) {
            self.nav_error = Some(error.to_string());
        }
        self.wait_for_load(&session).await;
        self.gate.clear_direct();
        self.pump();
        Ok(())
    }

    /// Wait for the load event, or stop at a dialog that blocks the page.
    async fn wait_for_load(&mut self, session: &str) {
        let _ = self
            .client
            .wait_event(
                Some(session),
                &["Page.loadEventFired", "Page.javascriptDialogOpening"],
                NAVIGATE_TIMEOUT,
            )
            .await;
    }

    async fn navigate_like(&mut self, method: &str, params: Value) -> Result<(), CdpError> {
        self.pump();
        if self.dialog().is_some() {
            return Err(CdpError::DialogOpen);
        }
        self.nav_error = None;
        let session = self.session().to_string();
        self.client.send(Some(&session), method, params).await?;
        self.wait_for_load(&session).await;
        self.pump();
        Ok(())
    }

    /// `delta` steps in history (`-1` back, `+1` forward): the entry
    /// list names the destination, then the page is taken to that entry.
    pub async fn navigate_history(&mut self, delta: i32) -> Result<(), CdpError> {
        self.pump();
        if self.dialog().is_some() {
            return Err(CdpError::DialogOpen);
        }
        let history = self.send("Page.getNavigationHistory", json!({})).await?;
        let entries = history["entries"].as_array().cloned().unwrap_or_default();
        let current = history["currentIndex"].as_i64().unwrap_or_default();
        let target = current + i64::from(delta);
        if target < 0 || target >= entries.len() as i64 {
            return Err(CdpError::Protocol(if delta < 0 {
                "no page further back in history".into()
            } else {
                "no page further forward in history".into()
            }));
        }
        let entry_id = entries[target as usize]["id"].clone();
        self.navigate_like("Page.navigateToHistoryEntry", json!({"entryId": entry_id}))
            .await
    }

    pub async fn reload(&mut self) -> Result<(), CdpError> {
        self.navigate_like("Page.reload", json!({"ignoreCache": false}))
            .await
    }

    pub async fn new_tab(&mut self) -> Result<(), CdpError> {
        let created = self
            .client
            .send(None, "Target.createTarget", json!({"url": "about:blank"}))
            .await?;
        let target_id = created["targetId"].as_str().unwrap_or_default().to_string();
        let attached = self
            .client
            .send(
                None,
                "Target.attachToTarget",
                json!({"targetId": target_id, "flatten": true}),
            )
            .await?;
        let tab = Tab {
            target_id,
            session_id: attached["sessionId"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        };
        let session = tab.session_id.as_str();
        self.client
            .send(Some(session), "Page.enable", json!({}))
            .await?;
        self.client
            .send(Some(session), "Runtime.enable", json!({}))
            .await?;
        self.client
            .send(
                Some(session),
                "Fetch.enable",
                json!({"patterns": [{"urlPattern": "*", "resourceType": "Document", "requestStage": "Request"}]}),
            )
            .await?;
        self.client
            .send(
                Some(session),
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": VIEWPORT_WIDTH,
                    "height": VIEWPORT_HEIGHT,
                    "deviceScaleFactor": 1,
                    "mobile": false,
                }),
            )
            .await?;
        self.tabs.push(tab);
        self.current = self.tabs.len() - 1;
        Ok(())
    }

    /// Close tab `index`; the last tab is blanked instead so the page
    /// commands always have a target.
    pub async fn close_tab(&mut self, index: usize) -> Result<(), CdpError> {
        if index >= self.tabs.len() {
            return Err(CdpError::Protocol(format!(
                "no tab {index}: {} open",
                self.tabs.len()
            )));
        }
        if self.tabs.len() == 1 {
            self.current = 0;
            return self.navigate("about:blank").await;
        }
        let tab = self.tabs.remove(index);
        self.dialogs.remove(&tab.session_id);
        let _ = self
            .client
            .send(
                None,
                "Target.closeTarget",
                json!({"targetId": tab.target_id}),
            )
            .await;
        self.current = self.current.min(self.tabs.len() - 1);
        Ok(())
    }

    pub async fn select_tab(&mut self, index: usize) -> Result<(), CdpError> {
        if index >= self.tabs.len() {
            return Err(CdpError::Protocol(format!(
                "no tab {index}: {} open",
                self.tabs.len()
            )));
        }
        self.current = index;
        let target_id = self.tabs[index].target_id.clone();
        let _ = self
            .client
            .send(
                None,
                "Target.activateTarget",
                json!({"targetId": target_id}),
            )
            .await;
        self.pump();
        Ok(())
    }

    pub async fn tabs(&mut self) -> Result<Vec<TabInfo>, CdpError> {
        let targets = self
            .client
            .send(None, "Target.getTargets", json!({}))
            .await?;
        let infos = targets["targetInfos"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        Ok(self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let info = infos.iter().find(|candidate| {
                    candidate["targetId"].as_str() == Some(tab.target_id.as_str())
                });
                TabInfo {
                    index,
                    url: info
                        .and_then(|i| i["url"].as_str())
                        .unwrap_or("about:blank")
                        .to_string(),
                    title: info
                        .and_then(|i| i["title"].as_str())
                        .unwrap_or_default()
                        .to_string(),
                    current: index == self.current,
                    dialog: self.dialogs.contains_key(&tab.session_id),
                }
            })
            .collect())
    }

    async fn resolve_point(&mut self, target: &Target) -> Result<(f64, f64), CdpError> {
        match target {
            Target::Point(x, y) => Ok((*x, *y)),
            Target::Ref(reference) => {
                let value = self
                    .evaluate(&format!("({RESOLVE_SCRIPT})({})", json!(reference)))
                    .await?;
                if value.get("error").is_some() {
                    return Err(CdpError::Protocol(format!(
                        "ref {reference} is not in the latest snapshot — take a new one"
                    )));
                }
                Ok((
                    value["x"].as_f64().unwrap_or_default(),
                    value["y"].as_f64().unwrap_or_default(),
                ))
            }
        }
    }

    /// Focus the target (or keep the focused element when `None`); with
    /// `select_all`, select its content so typed text replaces it.
    async fn focus(&mut self, target: Option<&Target>, select_all: bool) -> Result<(), CdpError> {
        match target {
            Some(Target::Ref(reference)) => {
                let value = self
                    .evaluate(&format!(
                        "({FOCUS_SCRIPT})({}, {})",
                        json!(reference),
                        select_all
                    ))
                    .await?;
                if value.get("error").is_some() {
                    return Err(CdpError::Protocol(format!(
                        "ref {reference} is not in the latest snapshot — take a new one"
                    )));
                }
                Ok(())
            }
            Some(Target::Point(x, y)) => self.mouse_click(*x, *y, "left", 1).await,
            None => {
                if self.evaluate(EDITABLE_SCRIPT).await? != Value::Bool(true) {
                    return Err(CdpError::Protocol(
                        "no editable element is focused — pass `ref` from the snapshot or click the field first"
                            .into(),
                    ));
                }
                if select_all {
                    self.evaluate(
                        "(() => { const a = document.activeElement; if (a && typeof a.select === 'function') a.select(); return true; })()",
                    )
                    .await?;
                }
                Ok(())
            }
        }
    }

    async fn mouse_click(
        &mut self,
        x: f64,
        y: f64,
        button: &str,
        count: u8,
    ) -> Result<(), CdpError> {
        self.during_page_work(
            "Input.dispatchMouseEvent",
            json!({"type": "mouseMoved", "x": x, "y": y}),
            DialogOutcome::Delivered,
        )
        .await?;
        for n in 1..=count {
            self.during_page_work(
                "Input.dispatchMouseEvent",
                json!({"type": "mousePressed", "x": x, "y": y, "button": button, "clickCount": n}),
                DialogOutcome::Delivered,
            )
            .await?;
            self.during_page_work(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseReleased", "x": x, "y": y, "button": button, "clickCount": n}),
                DialogOutcome::Delivered,
            )
            .await?;
        }
        Ok(())
    }

    pub async fn click(
        &mut self,
        target: &Target,
        button: &str,
        double: bool,
    ) -> Result<(), CdpError> {
        let (x, y) = self.resolve_point(target).await?;
        self.mouse_click(x, y, button, if double { 2 } else { 1 })
            .await
    }

    pub async fn hover(&mut self, target: &Target) -> Result<(), CdpError> {
        let (x, y) = self.resolve_point(target).await?;
        self.send(
            "Input.dispatchMouseEvent",
            json!({"type": "mouseMoved", "x": x, "y": y}),
        )
        .await
        .map(|_| ())
    }

    pub async fn type_text(
        &mut self,
        target: Option<&Target>,
        text: &str,
        replace: bool,
    ) -> Result<(), CdpError> {
        self.focus(target, replace).await?;
        self.during_page_work(
            "Input.insertText",
            json!({"text": text}),
            DialogOutcome::Delivered,
        )
        .await?;
        Ok(())
    }

    pub async fn press_key(&mut self, target: Option<&Target>, spec: &str) -> Result<(), CdpError> {
        let events = keys::key_sequence(spec).map_err(CdpError::Protocol)?;
        self.focus(target, false).await?;
        for event in &events {
            self.during_page_work(
                "Input.dispatchKeyEvent",
                event.to_params(),
                DialogOutcome::Delivered,
            )
            .await?;
        }
        Ok(())
    }

    pub async fn scroll(&mut self, direction: &str, amount: f64) -> Result<(), CdpError> {
        let (dx, dy) = match direction {
            "up" => (0.0, -amount),
            "down" => (0.0, amount),
            "left" => (-amount, 0.0),
            "right" => (amount, 0.0),
            other => {
                return Err(CdpError::Protocol(format!(
                    "unknown scroll direction {other:?} (up, down, left, right)"
                )));
            }
        };
        self.during_page_work(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel",
                "x": VIEWPORT_WIDTH / 2,
                "y": VIEWPORT_HEIGHT / 2,
                "deltaX": dx,
                "deltaY": dy,
            }),
            DialogOutcome::Delivered,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        Ok(())
    }

    /// Mark the current document so [`settle`](Self::settle) can tell a
    /// navigation that the next action starts. Returns its URL.
    pub async fn arm(&mut self) -> Option<String> {
        self.evaluate("(() => { window.__codesmithMark = 1; return location.href; })()")
            .await
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
    }

    /// After an action that may navigate (click, press, submit): wait for the
    /// new document to finish loading, or about 200 ms of quiet when nothing
    /// navigated.
    pub async fn settle(&mut self, before: Option<String>) {
        let deadline = Instant::now() + NAVIGATE_TIMEOUT;
        let mut quiet = 0u32;
        loop {
            match self
                .evaluate(
                    "({ href: location.href, fresh: typeof window.__codesmithMark === 'undefined', ready: document.readyState })",
                )
                .await
            {
                Ok(value) => {
                    let href = value["href"].as_str().unwrap_or_default();
                    let fresh = value["fresh"].as_bool().unwrap_or(false);
                    let navigated = fresh || before.as_deref().is_some_and(|b| b != href);
                    if !navigated {
                        quiet += 1;
                        if quiet >= SETTLE_QUIET_POLLS {
                            return;
                        }
                    } else if value["ready"].as_str() == Some("complete") {
                        return;
                    }
                }
                Err(CdpError::DialogOpen) => return,
                // A context destroyed mid-navigation: keep polling.
                Err(_) => quiet = 0,
            }
            if Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    pub async fn wait_for(
        &mut self,
        selector: Option<&str>,
        text: Option<&str>,
        timeout: Duration,
    ) -> Result<(), CdpError> {
        let condition = match (selector, text) {
            (Some(selector), _) => format!("document.querySelector({})", json!(selector)),
            (None, Some(text)) => format!(
                "document.body && document.body.innerText.includes({})",
                json!(text)
            ),
            (None, None) => {
                return Err(CdpError::Protocol("wait needs `selector` or `text`".into()));
            }
        };
        let expression = format!("!!({condition})");
        let deadline = Instant::now() + timeout;
        loop {
            match self.evaluate(&expression).await {
                Ok(Value::Bool(true)) => return Ok(()),
                Err(CdpError::DialogOpen) => return Err(CdpError::DialogOpen),
                // Not yet, or a context destroyed mid-navigation: keep polling.
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(CdpError::Protocol(format!(
                    "timed out after {} ms waiting for {}",
                    timeout.as_millis(),
                    selector.or(text).unwrap_or_default()
                )));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    pub async fn handle_dialog(
        &mut self,
        accept: bool,
        prompt_text: Option<&str>,
    ) -> Result<(), CdpError> {
        self.pump();
        if self.dialog().is_none() {
            return Err(CdpError::Protocol("no dialog is open".into()));
        }
        let mut params = json!({"accept": accept});
        if let Some(text) = prompt_text {
            params["promptText"] = json!(text);
        }
        self.send("Page.handleJavaScriptDialog", params).await?;
        let session = self.session().to_string();
        self.dialogs.remove(&session);
        // The page resumes; a load the dialog held back may follow.
        let _ = self
            .client
            .wait_event(
                Some(&session),
                &["Page.loadEventFired"],
                Duration::from_secs(2),
            )
            .await;
        self.pump();
        Ok(())
    }

    /// Capture the viewport (or the whole page) as PNG into `out_dir/name.png`.
    pub async fn screenshot(
        &mut self,
        full_page: bool,
        out_dir: &Path,
        name: &str,
    ) -> Result<Screenshot, CdpError> {
        let mut params = json!({"format": "png", "captureBeyondViewport": full_page});
        if full_page {
            let metrics = self.send("Page.getLayoutMetrics", json!({})).await?;
            let size = metrics
                .get("cssContentSize")
                .or_else(|| metrics.get("contentSize"))
                .cloned()
                .unwrap_or(Value::Null);
            let width = size["width"]
                .as_f64()
                .unwrap_or(VIEWPORT_WIDTH as f64)
                .min(SCREENSHOT_MAX_EDGE);
            let height = size["height"]
                .as_f64()
                .unwrap_or(VIEWPORT_HEIGHT as f64)
                .min(SCREENSHOT_MAX_EDGE);
            params["clip"] = json!({"x": 0, "y": 0, "width": width, "height": height, "scale": 1});
        }
        let result = self.send("Page.captureScreenshot", params).await?;
        let data = result["data"].as_str().unwrap_or_default();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|err| CdpError::Protocol(format!("decode screenshot: {err}")))?;
        let (width, height) = png_size(&bytes).unwrap_or((0, 0));
        tokio::fs::create_dir_all(out_dir)
            .await
            .map_err(|err| CdpError::Protocol(format!("create {}: {err}", out_dir.display())))?;
        let path = out_dir.join(format!("{name}.png"));
        tokio::fs::write(&path, &bytes)
            .await
            .map_err(|err| CdpError::Protocol(format!("write {}: {err}", path.display())))?;
        Ok(Screenshot {
            path,
            width,
            height,
            bytes: bytes.len(),
        })
    }
}

/// `(width, height)` from a PNG's IHDR.
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.get(..8) != Some(b"\x89PNG\r\n\x1a\n".as_slice()) {
        return None;
    }
    Some((
        u32::from_be_bytes(bytes[16..20].try_into().ok()?),
        u32::from_be_bytes(bytes[20..24].try_into().ok()?),
    ))
}
