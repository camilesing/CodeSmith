//! codesmith backend child process + REST client.
//!
//! Known limitations: `--port 0` is not supported by `codesmith serve`, so a
//! free port is picked by binding :0 and releasing before spawn (a small
//! loopback race, retried once on bind failure of the child). The child goes
//! down only through a drop of this handle or an explicit `shutdown`; a shell
//! killed outright (Force Quit, SIGKILL, an unhandled SIGTERM) runs neither,
//! and its backend outlives it — closing that needs a parent watch inside
//! the backend itself (kqueue `NOTE_EXIT` on macOS).
//!
//! A Finder/Dock launch (the installed app) arrives with launchd's
//! environment: the binary is then taken from the cargo install slot (that
//! PATH has no cargo bin dir), and the backend receives the login shell's
//! environment in its place — PATH, so the agent's shell commands see cargo,
//! node and homebrew, and what the rc files export (an API key a provider or
//! a web-search tool reads). A terminal launch (`codes ui`, preset `all`
//! from a shell) inherits the real environment and takes neither path. Known
//! limitation: the read is best effort under a deadline — a slow or broken rc
//! leaves launchd's environment in place.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use tokio::process::{Child, Command};
use tokio::time::sleep;

use super::log::dlog;

pub struct CodesmithProcess {
    pub base_url: String,
    pub token: String,
    client: reqwest::Client,
    /// Behind a lock: the shell's exit hook holds the backend through a
    /// shared `Arc<HostState>`, never a `&mut`.
    child: StdMutex<Option<Child>>,
}

fn pick_free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .context("codesmith backend: bind :0 to find a free port")?;
    Ok(listener.local_addr()?.port())
}

fn resolve_binary(configured: Option<&PathBuf>) -> Result<PathBuf> {
    if let Some(path) = configured {
        if path.is_file() {
            return Ok(path.clone());
        }
        bail!(
            "desktop.codesmith_path points at a missing file: {} \
             (fix the path, or unset it to use `codesmith` from PATH)",
            path.display()
        );
    }
    let from_path = which::which("codesmith").or_else(|err| {
        cargo_install_bin(std::env::var_os("CARGO_HOME"))
            .ok_or(err)
            .with_context(|| {
                "codesmith binary not found for the desktop backend: install it \
                 (cargo install --path crates/cli) or set desktop.codesmith_path"
            })
    })?;
    Ok(from_path)
}

/// `$CARGO_HOME/bin/codesmith` (default `~/.cargo/bin/codesmith`): where
/// `cargo install` puts it, and the one place a Finder-launched app can
/// still find it — launchd's PATH has no cargo bin dir.
fn cargo_install_bin(cargo_home: Option<OsString>) -> Option<PathBuf> {
    let home = cargo_home
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".cargo")))?;
    let bin = home.join("bin").join("codesmith");
    bin.is_file().then_some(bin)
}

/// The PATH launchd hands a Finder/Dock launch: no cargo bin, no homebrew.
#[cfg(target_os = "macos")]
const LAUNCHD_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Whether `path` is the GUI-launch PATH — the one the backend must not
/// inherit. Only macOS fixes that value; elsewhere the inherited PATH stands.
fn is_gui_launch_path(path: Option<&str>) -> bool {
    #[cfg(target_os = "macos")]
    {
        path == Some(LAUNCHD_PATH)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

/// Variables the shell sets for itself rather than the user's configuration.
#[cfg(unix)]
const SHELL_OWN: &[&str] = &["PWD", "OLDPWD", "SHLVL", "_"];

/// The login shell's environment, read for the backend of a GUI launch: the
/// agent's shell commands run `-c` under the backend's PATH, so launchd's
/// would hide cargo, node and homebrew from every tool call, and nothing the
/// rc files export (an API key a provider or a web-search tool reads) would
/// arrive at all. `$SHELL -ilc` (the rc files, not only the profile: PATH
/// commonly lives in `.zshrc`) prints a marker, then `env -0` — the external
/// `env` keeps fish's list-valued PATH from being joined with spaces, and NUL
/// separators keep a value with newlines whole — then the marker again, so
/// whatever an rc or logout hook prints around it is cut off. The shell's own
/// bookkeeping ([`SHELL_OWN`]) is left out. Best effort under a deadline: a
/// slow or broken rc leaves the inherited environment.
#[cfg(unix)]
async fn login_shell_env(shell: &str, deadline: Duration) -> Option<Vec<(OsString, OsString)>> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use tokio::io::AsyncReadExt;
    const MARK: &str = "__CODESMITH_ENV__";
    let mut child = Command::new(shell)
        .args([
            "-ilc",
            &format!("printf '%s' {MARK}; /usr/bin/env -0; printf '%s' {MARK}"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut out = Vec::new();
    // Read to end under the deadline: a hung rc file must not hold the
    // app's start, and a chatty one must not stall on a full pipe.
    let read = tokio::time::timeout(deadline, stdout.read_to_end(&mut out)).await;
    let _ = child.start_kill();
    let _ = child.wait().await;
    read.ok()?.ok()?;
    let mark = MARK.as_bytes();
    let start = out.windows(mark.len()).position(|w| w == mark)? + mark.len();
    let end = out[start..].windows(mark.len()).position(|w| w == mark)? + start;
    Some(
        out[start..end]
            .split(|&b| b == 0)
            .filter_map(|entry| {
                let eq = entry.iter().position(|&b| b == b'=')?;
                let (key, value) = (&entry[..eq], &entry[eq + 1..]);
                (!key.is_empty() && !SHELL_OWN.iter().any(|own| key == own.as_bytes())).then(|| {
                    (
                        OsStr::from_bytes(key).to_owned(),
                        OsStr::from_bytes(value).to_owned(),
                    )
                })
            })
            .collect(),
    )
}

/// Windows has no login shell to read: the backend keeps the inherited
/// environment.
#[cfg(not(unix))]
async fn login_shell_env(_shell: &str, _deadline: Duration) -> Option<Vec<(OsString, OsString)>> {
    None
}

impl CodesmithProcess {
    /// Point a process handle at an already-running runtime (tests only): the
    /// bridge's dispatch contract tests need a loopback fake, not a child.
    #[cfg(test)]
    pub fn for_test(base_url: String, token: String) -> Self {
        Self {
            base_url,
            token,
            client: reqwest::Client::new(),
            child: StdMutex::new(None),
        }
    }

    /// Spawn `codesmith serve --http` on a fresh loopback port with a fresh
    /// bearer token, and wait for `/health`.
    pub async fn spawn(codesmith_path: Option<&PathBuf>) -> Result<Self> {
        let binary = resolve_binary(codesmith_path)?;
        // A GUI launch's backend would inherit launchd's environment — a PATH
        // without cargo, node or homebrew, and none of what the rc files
        // export (an API key a provider or a web-search tool reads) — so the
        // login shell's goes in its place instead.
        let env = if is_gui_launch_path(std::env::var("PATH").ok().as_deref()) {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
            let env = login_shell_env(&shell, Duration::from_secs(3)).await;
            if env.is_some() {
                dlog!("codesmith desktop: backend environment taken from the login shell");
            }
            env
        } else {
            None
        };
        let mut last_err = None;
        for _ in 0..2 {
            let port = pick_free_port()?;
            let token = uuid::Uuid::new_v4().to_string();
            let mut command = Command::new(&binary);
            if let Some(env) = &env {
                command.envs(env.iter().cloned());
            }
            let child = command
                .arg("serve")
                .arg("--http")
                .arg("--port")
                .arg(port.to_string())
                // The token goes through the environment, never argv: `ps`
                // shows every user's process arguments, so `--auth-token
                // <token>` exposed the bearer that guards the runtime API
                // (approvals included) to any local process. The runtime
                // reads `CODESMITH_RUNTIME_TOKEN` ahead of generating one.
                .env("CODESMITH_RUNTIME_TOKEN", &token)
                .stdin(Stdio::null())
                // Inherit: the backend's own logs (engine errors, bind info)
                // belong in the desktop app's stderr, not a black hole.
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .spawn()
                .with_context(|| format!("spawn {} serve --http", binary.display()))?;
            // `kill_on_drop` ties the child to this handle; leak the handle
            // into the struct so the process lives until app shutdown.
            let base_url = format!("http://127.0.0.1:{port}");
            let this = Self {
                base_url,
                token,
                client: reqwest::Client::new(),
                child: StdMutex::new(Some(child)),
            };
            match this.wait_healthy().await {
                Ok(()) => {
                    dlog!(
                        "codesmith backend: {} serve --http on {}",
                        binary.display(),
                        this.base_url
                    );
                    return Ok(this);
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        bail!("codesmith backend failed to become healthy: {last_err:?}")
    }

    async fn wait_healthy(&self) -> Result<()> {
        for _ in 0..100 {
            if let Ok(resp) = self
                .client
                .get(format!("{}/health", self.base_url))
                .send()
                .await
            {
                if resp.status().is_success() {
                    return Ok(());
                }
            }
            sleep(Duration::from_millis(100)).await;
        }
        bail!("no /health response within 10s from {}", self.base_url)
    }

    /// SIGKILL the backend without reaping it. Synchronous — `start_kill`
    /// reaches `libc::kill` on the calling thread — so it is safe right
    /// before `std::process::exit`, which is where the shell's exit hook
    /// calls it: Tauri ends `run` with `process::exit`, running no
    /// destructors, so `kill_on_drop` alone never fired on a normal quit.
    /// A poisoned lock still kills; nothing on the way out may skip it.
    pub fn shutdown(&self) {
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(child) = child.as_mut() {
            let _ = child.start_kill();
        }
    }

    fn auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        builder.bearer_auth(&self.token)
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = self
            .auth(self.client.get(format!("{}{path}", self.base_url)))
            .send()
            .await
            .with_context(|| format!("GET {path}"))?;
        if !resp.status().is_success() {
            bail!("GET {path}: {}", resp.status());
        }
        resp.json()
            .await
            .with_context(|| format!("GET {path} body"))
    }

    /// GET where a 404 is a definite "no such resource" rather than an
    /// error; every other non-success stays loud.
    pub async fn get_optional<T: DeserializeOwned>(&self, path: &str) -> Result<Option<T>> {
        let resp = self
            .auth(self.client.get(format!("{}{path}", self.base_url)))
            .send()
            .await
            .with_context(|| format!("GET {path}"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            bail!("GET {path}: {}", resp.status());
        }
        Ok(Some(
            resp.json()
                .await
                .with_context(|| format!("GET {path} body"))?,
        ))
    }

    pub async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T> {
        let resp = self
            .auth(self.client.post(format!("{}{path}", self.base_url)))
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {path}"))?;
        if !resp.status().is_success() {
            bail!(
                "POST {path}: {} {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        resp.json()
            .await
            .with_context(|| format!("POST {path} body"))
    }

    /// PUT with a JSON body — the runtime's whole-list replacements (the
    /// available-models catalog). Non-success carries the body, which holds
    /// the runtime's `{"error":{"message"}}`.
    pub async fn put<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T> {
        let resp = self
            .auth(self.client.put(format!("{}{path}", self.base_url)))
            .json(body)
            .send()
            .await
            .with_context(|| format!("PUT {path}"))?;
        if !resp.status().is_success() {
            bail!(
                "PUT {path}: {} {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        resp.json()
            .await
            .with_context(|| format!("PUT {path} body"))
    }

    /// POST whose failure the caller renders as words rather than an error
    /// state (a command result notice): the inner `Err` carries the
    /// runtime's own message from its `{"error":{"message"}}` body, so a
    /// 409 reads as the runtime's conflict sentence instead of
    /// `POST …: 409 {…}`. Transport-level trouble stays an outer `Err`.
    pub async fn post_with_error_message<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<std::result::Result<T, String>> {
        let resp = self
            .auth(self.client.post(format!("{}{path}", self.base_url)))
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {path}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            let message = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|body| {
                    body.pointer("/error/message")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Ok(Err(message));
        }
        resp.json()
            .await
            .with_context(|| format!("POST {path} body"))
            .map(Ok)
    }

    /// POST a waterfall settlement (approval decision / question answers).
    /// HTTP 404 reads as `Ok(false)`: the runtime answers 404 when nothing is
    /// pending, and a late client answer after the runtime's own timeout or
    /// decision must stay an idempotent no-op, not an error.
    pub async fn post_settle(&self, path: &str, body: &serde_json::Value) -> Result<bool> {
        let resp = self
            .auth(self.client.post(format!("{}{path}", self.base_url)))
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {path}"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !resp.status().is_success() {
            bail!(
                "POST {path}: {} {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        Ok(true)
    }

    pub async fn post_empty(&self, path: &str) -> Result<()> {
        let resp = self
            .auth(self.client.post(format!("{}{path}", self.base_url)))
            .json(&serde_json::json!({}))
            .send()
            .await
            .with_context(|| format!("POST {path}"))?;
        if !resp.status().is_success() {
            bail!(
                "POST {path}: {} {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        Ok(())
    }

    pub async fn patch<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T> {
        let resp = self
            .auth(self.client.patch(format!("{}{path}", self.base_url)))
            .json(body)
            .send()
            .await
            .with_context(|| format!("PATCH {path}"))?;
        if !resp.status().is_success() {
            bail!(
                "PATCH {path}: {} {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        resp.json()
            .await
            .with_context(|| format!("PATCH {path} body"))
    }

    pub async fn delete<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = self
            .auth(self.client.delete(format!("{}{path}", self.base_url)))
            .send()
            .await
            .with_context(|| format!("DELETE {path}"))?;
        if !resp.status().is_success() {
            bail!(
                "DELETE {path}: {} {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        resp.json()
            .await
            .with_context(|| format!("DELETE {path} body"))
    }

    /// One request whose HTTP failure the caller classifies by status (the
    /// queue mutations map 404/409 onto client error codes). Transport
    /// trouble stays an outer `Err`; an HTTP failure is
    /// `Ok(Err((status, message)))` carrying the runtime's own
    /// `{"error":{"message"}}` text when it sent one.
    pub async fn request_with_status(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<std::result::Result<serde_json::Value, (reqwest::StatusCode, String)>> {
        let mut builder = self
            .client
            .request(method.clone(), format!("{}{path}", self.base_url));
        if let Some(body) = body {
            builder = builder.json(body);
        }
        let resp = self
            .auth(builder)
            .send()
            .await
            .with_context(|| format!("{method} {path}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let message = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|body| {
                    body.pointer("/error/message")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Ok(Err((status, message)));
        }
        resp.json()
            .await
            .with_context(|| format!("{method} {path} body"))
            .map(Ok)
    }

    /// A long-lived SSE body as raw text chunks; the caller parses `data:`
    /// lines (keep-alive comments carry no data and are skipped naturally).
    pub async fn get_sse_lines(
        &self,
        path: &str,
    ) -> Result<futures_util::stream::BoxStream<'static, Result<String>>> {
        use futures_util::StreamExt;
        let resp = self
            .auth(self.client.get(format!("{}{path}", self.base_url)))
            .send()
            .await
            .with_context(|| format!("GET {path} (sse)"))?;
        if !resp.status().is_success() {
            bail!("GET {path}: {}", resp.status());
        }
        // Decoded across chunk boundaries: a multi-byte character straddling
        // two reads stays whole.
        let mut carry = Vec::new();
        Ok(resp
            .bytes_stream()
            .map(move |chunk| {
                let err = |err: reqwest::Error| anyhow::anyhow!("sse body: {err}");
                chunk
                    .map(|bytes| super::decode_utf8_prefix(&mut carry, &bytes))
                    .map_err(err)
            })
            .boxed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    /// Found in the desktop: a Finder-launched app (launchd's PATH) could not
    /// find the backend the error message itself says to `cargo install`.
    #[test]
    fn the_cargo_install_slot_is_found_without_a_path() {
        let root = std::env::temp_dir().join(format!("cds-cargo-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.as_os_str().to_owned();
        assert_eq!(cargo_install_bin(Some(home.clone())), None);
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("bin").join("codesmith"), b"").unwrap();
        assert_eq!(
            cargo_install_bin(Some(home)),
            Some(root.join("bin").join("codesmith"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Only the GUI-launch PATH reads as one: a terminal's PATH (homebrew
    /// prepended, say) must keep the backend on the inherited environment.
    #[test]
    fn only_the_launchd_path_reads_as_a_gui_launch() {
        if cfg!(target_os = "macos") {
            assert!(is_gui_launch_path(Some(LAUNCHD_PATH)));
            assert!(!is_gui_launch_path(Some("/usr/bin:/bin")));
        }
        assert!(!is_gui_launch_path(Some("/opt/homebrew/bin:/usr/bin:/bin")));
        assert!(!is_gui_launch_path(None));
    }

    /// A stand-in login shell: prints whatever `rc` holds (what a chatty rc
    /// file leaves on stdout), then runs the `-ilc` script.
    fn fake_shell(root: &PathBuf) -> PathBuf {
        let shell = root.join("shell");
        std::fs::write(
            &shell,
            format!(
                "#!/bin/sh\n. {}\nshift\nexec /bin/sh -c \"$1\"\n",
                root.join("rc").display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        shell
    }

    /// The rc files' exports arrive whole — PATH and an exported variable
    /// with spaces alike — while whatever an rc printed before the marker and
    /// the shell's own bookkeeping stay out.
    #[tokio::test]
    async fn the_login_shell_env_is_the_rc_files_exports_minus_the_shells_own() {
        let root = std::env::temp_dir().join(format!("cds-login-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let shell = fake_shell(&root);
        let shell = shell.to_string_lossy().into_owned();
        std::fs::write(
            root.join("rc"),
            "export PATH=/one/bin:/usr/bin:/bin\nexport CODESMITH_TEST_RC='two words'\necho noisy rc\n",
        )
        .unwrap();
        let env = login_shell_env(&shell, Duration::from_secs(10))
            .await
            .expect("the login environment");
        let get = |key: &str| {
            env.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            get("PATH").as_deref(),
            Some(OsStr::new("/one/bin:/usr/bin:/bin"))
        );
        assert_eq!(
            get("CODESMITH_TEST_RC").as_deref(),
            Some(OsStr::new("two words"))
        );
        for own in SHELL_OWN {
            assert!(get(own).is_none(), "{own} is the shell's own bookkeeping");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_login_shell_that_hangs_yields_nothing() {
        let root = std::env::temp_dir().join(format!("cds-login-hang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let shell = fake_shell(&root);
        std::fs::write(root.join("rc"), "sleep 5\n").unwrap();
        assert!(
            login_shell_env(&shell.to_string_lossy(), Duration::from_millis(300))
                .await
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
