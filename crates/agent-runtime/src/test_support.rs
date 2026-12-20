//! Shared test-only helpers.
//!
//! These helpers are compiled unconditionally (not `cfg(test)`-gated) so they
//! remain visible to dependent crates' test builds — dependencies are not
//! built with `cfg(test)`, so a `cfg(test)`-gated helper would be invisible
//! cross-crate. They are only ever *invoked* from test contexts, where env
//! mutation is serialised by [`lock_test_env`]'s process-wide mutex.
#![allow(unsafe_code)] // env-var mutation (2024-edition set_var/remove_var) guarded by lock_test_env

#[cfg(any(test, feature = "test-support"))]
pub mod mock_llm;

use std::ffi::{OsStr, OsString};
use std::sync::{Mutex, MutexGuard, OnceLock};

fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Acquire the process-wide env-var mutex.
///
/// If a prior test panicked while holding the lock, recover the guard instead
/// of cascading failures across unrelated tests.
pub fn lock_test_env() -> MutexGuard<'static, ()> {
    match env_lock().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Restore one environment variable when dropped.
///
/// Callers that mutate process-global environment variables must hold
/// [`lock_test_env`] until after this guard is dropped.
pub struct EnvVarGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvVarGuard {
    pub fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        let previous = std::env::var_os(key);
        // SAFETY: callers hold the process-wide test env mutex.
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }

    pub fn remove(key: &'static str) -> Self {
        let previous = std::env::var_os(key);
        // SAFETY: callers hold the process-wide test env mutex.
        unsafe { std::env::remove_var(key) };
        Self { key, previous }
    }

    pub fn previous(&self) -> Option<OsString> {
        self.previous.clone()
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        // SAFETY: callers hold the process-wide test env mutex until after this
        // guard is dropped.
        unsafe {
            if let Some(value) = self.previous.take() {
                std::env::set_var(self.key, value);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }
}

/// Find the byte position of the first divergence between two strings,
/// returning a windowed view (`±32 bytes` around the divergence) so failures
/// in cache-prefix-stability tests show *which* bytes drifted, not just that
/// they did. Returns `None` when the strings are byte-identical.
pub fn first_divergence(a: &str, b: &str) -> Option<(usize, String, String)> {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    let max = a_bytes.len().min(b_bytes.len());
    for i in 0..max {
        if a_bytes[i] != b_bytes[i] {
            let lo = i.saturating_sub(32);
            let a_hi = (i + 32).min(a_bytes.len());
            let b_hi = (i + 32).min(b_bytes.len());
            let a_ctx = String::from_utf8_lossy(&a_bytes[lo..a_hi]).into_owned();
            let b_ctx = String::from_utf8_lossy(&b_bytes[lo..b_hi]).into_owned();
            return Some((i, a_ctx, b_ctx));
        }
    }
    if a_bytes.len() != b_bytes.len() {
        return Some((
            max,
            format!("(len={})", a_bytes.len()),
            format!("(len={})", b_bytes.len()),
        ));
    }
    None
}

/// Redirect `CODESMITH_HOME` to a temporary directory for tests that write
/// team files, mailbox data, or plan files. Drop restores the original value.
///
/// Callers must hold [`lock_test_env`] while this guard is alive.
pub struct ScopedCodeSmithHome {
    _env_guard: EnvVarGuard,
    _tempdir: tempfile::TempDir,
}

impl Default for ScopedCodeSmithHome {
    fn default() -> Self {
        Self::new()
    }
}

impl ScopedCodeSmithHome {
    pub fn new() -> Self {
        let tempdir = tempfile::tempdir().expect("tempdir for CODESMITH_HOME");
        let env_guard = EnvVarGuard::set("CODESMITH_HOME", tempdir.path());
        Self {
            _env_guard: env_guard,
            _tempdir: tempdir,
        }
    }

    pub fn path(&self) -> &std::path::Path {
        self._tempdir.path()
    }
}

/// Acquire the process-wide env lock and scope `CODESMITH_HOME` to a fresh
/// tempdir in one guard, so engine construction resolves no real-home state:
/// the mods global root, the mod/extension state stores, and plugin tools
/// all resolve through `codesmith_home()`, which `CODESMITH_HOME` overrides.
///
/// Field order is load-bearing — `_home` drops first and restores the env
/// var while `_lock` is still held. Does not touch `HOME` itself; tests that
/// exercise raw `$HOME` resolution keep `lock_test_env` plus their own
/// `HOME` guard.
pub struct HermeticEnv {
    _home: ScopedCodeSmithHome,
    _lock: MutexGuard<'static, ()>,
}

impl Default for HermeticEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl HermeticEnv {
    pub fn new() -> Self {
        let _lock = lock_test_env();
        Self {
            _home: ScopedCodeSmithHome::new(),
            _lock,
        }
    }
}

/// The sandbox runtime for tests that only exercise shell job machinery —
/// spawn, background, wait, kill — under the default (confining) policy.
///
/// Windows has no sandbox backend and the default runtime fails closed
/// there (`SANDBOX_UNAVAILABLE`; docs/CONFIGURATION.md, `sandbox_mode`), so
/// such tests run the way a Windows user configures the product — the
/// sandbox disabled — while Unix keeps the default sandboxed posture.
pub fn shell_job_sandbox_runtime() -> codesmith_sandbox::runtime::SandboxRuntimeConfig {
    if cfg!(windows) {
        codesmith_sandbox::runtime::SandboxRuntimeConfig {
            enabled: false,
            ..Default::default()
        }
    } else {
        Default::default()
    }
}

/// Assert two strings are byte-identical, panicking with a windowed diff
/// around the first divergence when they aren't. Used by the prefix-cache
/// stability harness (#263, #280) to pin construction surfaces that land in
/// DeepSeek's KV cache prefix.
#[track_caller]
pub fn assert_byte_identical(label: &str, a: &str, b: &str) {
    if let Some((pos, a_ctx, b_ctx)) = first_divergence(a, b) {
        panic!(
            "{label}: prompt construction is non-deterministic — first diff at byte {pos}\n\
             ── side A (±32B) ──\n{a_ctx:?}\n── side B (±32B) ──\n{b_ctx:?}",
        );
    }
}

/// Transcript helper for projection tests (todo/plan folds): an assistant
/// message carrying one tool call with a stable id, so tests can pair it
/// with a [`tool_result`] of the same id.
pub fn assistant_tool_use(
    id: &str,
    name: &str,
    input: serde_json::Value,
) -> codesmith_agent::models::Message {
    codesmith_agent::models::Message {
        role: "assistant".to_string(),
        content: vec![codesmith_agent::models::ContentBlock::ToolUse {
            id: id.to_string(),
            name: name.to_string(),
            input,
            caller: None,
        }],
    }
}

/// Transcript helper for projection tests: a user message carrying the
/// tool result for `id` (`is_error: Some(true)` marks a failed call, which
/// the folds must skip).
pub fn tool_result(id: &str, is_error: bool) -> codesmith_agent::models::Message {
    codesmith_agent::models::Message {
        role: "user".to_string(),
        content: vec![codesmith_agent::models::ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            content: "ok".to_string(),
            is_error: Some(is_error),
            content_blocks: None,
        }],
    }
}
