//! Finding and launching the Chromium the `browser` tool drives.
//!
//! Discovery order: `CODESMITH_BROWSER_PATH` (an explicit executable — a value
//! that does not name a file is a misconfiguration and fails loud, never a
//! silent fallback), the platform's installed Chrome / Chromium / Edge /
//! Brave, then the Playwright browsers cache (`chromium-*` before
//! `chromium_headless_shell-*`, highest revision first). Launch is headless
//! with a throwaway profile, so the user's own browser profile, cookies and
//! extensions are never touched.
//!
//! What this module does not do: download a browser. A machine with none of
//! the candidates gets the remedy (install one, or point
//! `CODESMITH_BROWSER_PATH` at an executable) in the error text.

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};

/// Executable override for the driven Chromium.
pub const ENV_BROWSER_PATH: &str = "CODESMITH_BROWSER_PATH";
/// How long a fresh Chromium may take to publish its debugging port (a cold
/// first launch on a slow disk is the slow case).
const PORT_FILE_TIMEOUT: Duration = Duration::from_secs(20);
/// Diagnostics kept from the child's stderr for a failed launch.
const STDERR_CAP: usize = 8 * 1024;

/// The Chromium process, held by a keeper task so its lifetime is the
/// runtime's: when the runtime shuts down (every `codesmith` exit path that
/// unwinds) the task is dropped, the `Child` with it, and `kill_on_drop`
/// ends the browser. Dropping every sender (`Browser` dropped without a
/// shutdown) kills it too. Known limitation: a `std::process::exit` or a
/// signal that skips unwinding leaves the browser running; the next launch
/// sweeps its stale profile directory.
#[derive(Clone)]
pub struct ProcessHandle {
    pid: u32,
    commands: mpsc::UnboundedSender<()>,
    exited: watch::Receiver<Option<ExitStatus>>,
}

impl ProcessHandle {
    /// The browser process id, for diagnostics and liveness checks.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Ask the keeper to kill the browser.
    pub async fn kill(&self) {
        let _ = self.commands.send(());
    }

    /// Resolve once the browser has exited (after a `Browser.close` or a
    /// kill); `None` when the keeper is gone.
    pub async fn exited(&mut self) -> Option<ExitStatus> {
        self.exited.changed().await.ok()?;
        *self.exited.borrow()
    }
}

/// A running Chromium plus what the client needs to attach to it.
pub struct Launched {
    pub process: ProcessHandle,
    /// The debugging port Chrome picked (`--remote-debugging-port=0`).
    pub port: u16,
    /// The browser endpoint path under the port (`/devtools/browser/<id>`).
    pub browser_ws_path: String,
    /// The process's stderr tail, for a launch or mid-session failure.
    pub stderr: Arc<Mutex<String>>,
}

impl Launched {
    /// The stderr tail, for error text.
    pub fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }
}

/// Resolve the executable: the env override, an installed browser, or the
/// Playwright cache. The error names every place that was looked.
pub fn find_executable() -> Result<PathBuf, String> {
    let explicit = std::env::var_os(ENV_BROWSER_PATH).filter(|v| !v.is_empty());
    resolve(explicit.as_deref())
}

/// `find_executable` with the override as a parameter (the env read is the
/// only impure part). An override that names no file fails loud.
fn resolve(explicit: Option<&std::ffi::OsStr>) -> Result<PathBuf, String> {
    if let Some(explicit) = explicit {
        let path = PathBuf::from(explicit);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!(
                "{ENV_BROWSER_PATH} names no executable file: {}",
                Path::new(explicit).display()
            ))
        };
    }
    let mut tried: Vec<String> = Vec::new();
    for candidate in platform_candidates() {
        if candidate.is_file() {
            return Ok(candidate);
        }
        tried.push(candidate.display().to_string());
    }
    for candidate in playwright_cache_candidates() {
        if candidate.is_file() {
            return Ok(candidate);
        }
        tried.push(candidate.display().to_string());
    }
    Err(format!(
        "no Chromium found — install Chrome, Chromium or Edge, or set {ENV_BROWSER_PATH} to an executable (looked: {})",
        tried.join(", ")
    ))
}

/// Installed browsers for this platform, in preference order.
fn platform_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(target_os = "macos")]
    {
        let mut bases = vec![PathBuf::from("/Applications")];
        if let Some(home) = dirs::home_dir() {
            bases.push(home.join("Applications"));
        }
        for base in bases {
            for (app, bin) in [
                ("Google Chrome", "Google Chrome"),
                ("Chromium", "Chromium"),
                ("Microsoft Edge", "Microsoft Edge"),
                ("Brave Browser", "Brave Browser"),
            ] {
                out.push(base.join(format!("{app}.app/Contents/MacOS/{bin}")));
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        for name in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "microsoft-edge-stable",
            "brave-browser",
        ] {
            if let Some(found) = lookup_in_path(name) {
                out.push(found);
            }
        }
    }
    #[cfg(windows)]
    {
        for (var, rel) in [
            ("PROGRAMFILES", "Google\\Chrome\\Application\\chrome.exe"),
            (
                "PROGRAMFILES(X86)",
                "Google\\Chrome\\Application\\chrome.exe",
            ),
            ("LOCALAPPDATA", "Google\\Chrome\\Application\\chrome.exe"),
            (
                "PROGRAMFILES(X86)",
                "Microsoft\\Edge\\Application\\msedge.exe",
            ),
            ("PROGRAMFILES", "Microsoft\\Edge\\Application\\msedge.exe"),
            ("LOCALAPPDATA", "Chromium\\Application\\chrome.exe"),
        ] {
            if let Some(base) = std::env::var_os(var) {
                out.push(PathBuf::from(base).join(rel));
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = &mut out;
    }
    out
}

#[cfg(target_os = "linux")]
fn lookup_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// The Playwright browsers cache, full Chromium before the headless shell,
/// higher revisions first. Executable layouts per platform follow
/// Playwright's own registry.
fn playwright_cache_candidates() -> Vec<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        dirs::home_dir().map(|h| h.join("Library").join("Caches").join("ms-playwright"))
    } else if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|v| PathBuf::from(v).join("ms-playwright"))
    } else {
        dirs::home_dir().map(|h| h.join(".cache").join("ms-playwright"))
    };
    let Some(base) = base else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut found: Vec<(bool, u64, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let (shell, rest) = if let Some(rest) = name.strip_prefix("chromium_headless_shell-") {
                (true, rest)
            } else if let Some(rest) = name.strip_prefix("chromium-") {
                (false, rest)
            } else {
                return None;
            };
            let revision = rest
                .trim_end_matches(|c: char| !c.is_ascii_digit())
                .parse::<u64>()
                .ok()?;
            Some((shell, revision, entry.path()))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out = Vec::new();
    for (_, _, dir) in found {
        for rel in [
            "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac-arm64/Chromium.app/Contents/MacOS/Chromium",
            "chrome-mac-x64/Chromium.app/Contents/MacOS/Chromium",
            "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
            "chrome-mac/headless_shell",
            "chrome-mac-arm64/headless_shell",
            "chrome-mac-x64/headless_shell",
            "chrome-linux/chrome",
            "chrome-linux64/chrome",
            "chrome-linux/headless_shell",
            "chrome-linux64/headless_shell",
            "chrome-win/chrome.exe",
            "chrome-win64/chrome.exe",
            "chrome-win/headless_shell.exe",
        ] {
            out.push(dir.join(rel));
        }
    }
    out
}

/// Launch a headless Chromium with a throwaway profile and wait for it to
/// publish its debugging port. The child is killed when dropped.
pub async fn launch(exe: &Path) -> Result<Launched, String> {
    let user_data_dir = std::env::temp_dir().join(format!(
        "codesmith-browser-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let headless_shell = exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("headless_shell"));
    let mut cmd = Command::new(exe);
    cmd.arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", user_data_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-extensions")
        .arg("--disable-background-networking")
        .arg("--disable-component-update")
        .arg("--disable-sync")
        .arg("--disable-gpu")
        .arg("--hide-scrollbars")
        .arg("--mute-audio")
        .arg("--window-size=1280,800")
        .arg("--disable-features=TranslateUI,MediaRouter,OptimizationHints,AutofillServerCommunication")
        .arg("--disable-dev-shm-usage")
        .arg("--password-store=basic")
        .arg("--use-mock-keychain")
        .arg("--no-service-autorun")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if !headless_shell {
        cmd.arg("--headless=new");
    }
    cmd.arg("about:blank");
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("launch {}: {err}", exe.display()))?;
    let stderr = Arc::new(Mutex::new(String::new()));
    if let Some(mut pipe) = child.stderr.take() {
        let sink = stderr.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = [0u8; 2048];
            loop {
                match pipe.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut tail) = sink.lock()
                            && tail.len() < STDERR_CAP
                        {
                            tail.push_str(&String::from_utf8_lossy(&buf[..n]));
                        }
                    }
                }
            }
        });
    }
    let port_file = user_data_dir.join("DevToolsActivePort");
    let started = Instant::now();
    loop {
        if let Ok(text) = tokio::fs::read_to_string(&port_file).await
            && !text.is_empty()
        {
            let mut lines = text.lines();
            let port = lines.next().and_then(|l| l.trim().parse::<u16>().ok());
            let path = lines
                .next()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .unwrap_or("/devtools/browser")
                .to_string();
            if let Some(port) = port {
                let process = keep(child, user_data_dir).await;
                // A leftover profile is a tree of thousands of files: the
                // sweep stays off the runtime (no blocking I/O inline).
                tokio::task::spawn_blocking(sweep_stale_profiles);
                return Ok(Launched {
                    process,
                    port,
                    browser_ws_path: path,
                    stderr,
                });
            }
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            let tail = stderr
                .lock()
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            return Err(format!(
                "{} exited before publishing its debugging port ({status}); stderr: {tail}",
                exe.display()
            ));
        }
        if started.elapsed() > PORT_FILE_TIMEOUT {
            let _ = child.kill().await;
            return Err(format!(
                "{} did not publish DevToolsActivePort within {} s",
                exe.display(),
                PORT_FILE_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Hand the child to a keeper task: it reaps the exit, kills on command,
/// kills when every handle is dropped, and removes the profile directory
/// once the browser is gone.
async fn keep(mut child: Child, user_data_dir: PathBuf) -> ProcessHandle {
    let pid = child.id().unwrap_or_default();
    let (commands, mut inbox) = mpsc::unbounded_channel::<()>();
    let (exited_tx, exited_rx) = watch::channel(None);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                status = child.wait() => {
                    if let Ok(status) = status {
                        let _ = exited_tx.send(Some(status));
                    }
                    break;
                }
                command = inbox.recv() => match command {
                    Some(()) => {
                        let _ = child.kill().await;
                    }
                    None => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        break;
                    }
                },
            }
        }
        let _ = tokio::fs::remove_dir_all(&user_data_dir).await;
    });
    ProcessHandle {
        pid,
        commands,
        exited: exited_rx,
    }
}

/// Remove profile directories a previous process left behind (a browser
/// whose owner exited without unwinding). A day old, so a live browser from
/// a concurrent process is never touched.
fn sweep_stale_profiles() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let cutoff = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(24 * 60 * 60))
        .unwrap_or(std::time::SystemTime::now());
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("codesmith-browser-") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::SystemTime::now());
        if modified < cutoff {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_is_honoured_and_a_bad_one_fails_loud() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("fake-chrome");
        std::fs::write(&exe, "#!/bin/sh\n").expect("write");
        let found = resolve(Some(exe.as_os_str()));
        let missing = resolve(Some(dir.path().join("missing").as_os_str()));
        assert_eq!(found.as_deref(), Ok(exe.as_path()));
        let missing = missing.expect_err("a bad override must not fall back");
        assert!(
            missing.starts_with("CODESMITH_BROWSER_PATH names no executable file"),
            "{missing}"
        );
    }

    /// `ps` state of a pid: `Z`/missing once the process is gone.
    #[cfg(unix)]
    fn process_state(pid: u32) -> String {
        let pid = pid.to_string();
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid.as_str()])
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .unwrap_or_default()
    }

    /// The keeper owns the browser: shutting the runtime down without a
    /// `close` (every CLI exit path that unwinds) must end the process.
    #[cfg(unix)]
    #[test]
    #[ignore = "needs a Chrome/Chromium/Edge executable on this machine — run with --ignored"]
    fn dropping_the_runtime_kills_the_browser() {
        use super::super::cdp::{Browser, NavGate};
        assert!(
            find_executable().is_ok(),
            "run with --ignored on a machine with Chrome, Chromium or Edge installed (or CODESMITH_BROWSER_PATH)"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (browser, pid) = runtime.block_on(async {
            let browser = Browser::launch(NavGate::new(None)).await.expect("launch");
            let pid = browser.process_pid();
            (browser, pid)
        });
        drop(browser);
        runtime.shutdown_background();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = process_state(pid);
            if state.is_empty() || state.starts_with('Z') {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Chromium {pid} outlived its runtime: {state}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn playwright_layouts_prefer_full_chromium_over_the_headless_shell() {
        let candidates = playwright_cache_candidates();
        if let Some(first_shell) = candidates
            .iter()
            .position(|p| p.to_string_lossy().contains("headless_shell"))
        {
            let full = candidates
                .iter()
                .take(first_shell)
                .any(|p| !p.to_string_lossy().contains("headless_shell"));
            assert!(
                full,
                "a full Chromium revision must be tried before any headless shell"
            );
        }
    }
}
