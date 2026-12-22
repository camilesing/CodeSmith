//! Launching the CodeSmith desktop UI in place of the interactive REPL.
//!
//! When the resolved preset is `all` and the command was about to enter the
//! interactive REPL, the CLI starts the desktop app (a Tauri shell that owns
//! its own `codesmith serve --http` backend) and exits; the terminal REPL is
//! reachable by any other preset or `[desktop] enabled = false`.
//!
//! `codesmith ui` (the `Ui` subcommand, `codes ui` through the alias) is the
//! developer entry: from inside a checkout it starts the Tauri shell in the
//! foreground, so one command replaces the two-terminal dance. By default the
//! shell embeds the built `desktop/ui/dist` and runs in release (cargo
//! feature `tauri/custom-protocol`) — no vite, no esbuild, five processes
//! instead of eight. `--dev` starts the dev stack instead: vite on :1420
//! (spawned unless something already serves there) plus the debug shell
//! loading from it, for frontend work. The command is single-instance: both
//! modes take one advisory lock at `<codesmith home>/desktop/ui.lock` and
//! hold it for the whole run, so a second `codes ui` refuses up front
//! instead of opening a shell that spawns a backend and then dies on the
//! bridge's :1421 bind.
//!
//! Known limitations: the decision reads the *resolved* preset name, so an
//! `all` selection whose explicit keys deviate (reported as `diy`) still
//! opens the desktop; the app is spawned detached and its lifecycle is not
//! monitored (the app fails loud on its own missing backend); app discovery
//! checks file existence only, not that the file is the right binary. The
//! `ui` subcommand is checkout-scoped — an installed app still opens via
//! preset `all` — and its :1420 readiness check is a bare TCP probe, so
//! another listener on the port is reused as if it were vite. Its
//! single-instance guard covers this CLI entry only: the installed app
//! (preset `all`), a bare `cargo run` in `desktop/src-tauri`, or a second
//! `CODESMITH_HOME` take no lock here and still collide on the bridge port.
//! Its bundled mode notices a rebuilt dist only through `dist/index.html`'s
//! mtime against the shell binary in the default target directory: a
//! `CARGO_TARGET_DIR` / `build.target-dir` redirect disables the check, and a
//! dist changed without `index.html` being rewritten is served stale until
//! the shell recompiles.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::config::Config;

/// macOS app-bundle binary path for an installed desktop app. The bundle's
/// executable keeps the cargo bin name (tauri's `mainBinaryName` is unset);
/// the Finder name and Dock label come from `productName`.
#[cfg(target_os = "macos")]
const INSTALLED_APP: &str = "/Applications/CodeSmith.app/Contents/MacOS/codesmith-desktop";
#[cfg(not(target_os = "macos"))]
const INSTALLED_APP: &str = "/usr/local/bin/codesmith-desktop";

/// What the CLI should do instead of starting the terminal REPL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopLaunch {
    /// Start this app, then exit the CLI.
    Run { app: PathBuf },
    /// Keep the terminal REPL.
    Skip(&'static str),
    /// Refuse to continue (fail-loud with the build instructions).
    Fail(String),
}

/// Resolve the desktop launch decision for one REPL entry.
///
/// `preset` is the resolved (applied) preset name; `app_exists` is injected
/// so the decision is unit-testable without files on disk.
pub fn resolve_desktop_launch(
    preset: &str,
    config: &Config,
    app_exists: impl Fn(&Path) -> bool,
) -> DesktopLaunch {
    let desktop = config.desktop.clone().unwrap_or_default();
    if desktop.enabled == Some(false) {
        return DesktopLaunch::Skip("[desktop] enabled = false");
    }
    if preset != "all" {
        return DesktopLaunch::Skip("resolved preset is not 'all'");
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("CODESMITH_DESKTOP_APP") {
        candidates.push(PathBuf::from(path));
    }
    if let Some(path) = desktop.app_path {
        candidates.push(PathBuf::from(path));
    }
    candidates.push(codesmith_home_app());
    candidates.push(PathBuf::from(INSTALLED_APP));
    for candidate in &candidates {
        if app_exists(candidate) {
            return DesktopLaunch::Run {
                app: candidate.clone(),
            };
        }
    }
    let listed = candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    DesktopLaunch::Fail(format!(
        "preset 'all' opens the CodeSmith desktop UI, but no app was found \
         (looked in {listed}). Build it with `cargo tauri build` in desktop/ \
         (see docs/DESKTOP.md), set [desktop] app_path, or disable with \
         [desktop] enabled = false"
    ))
}

/// The user-scoped install slot: `$CODESMITH_HOME/desktop/codesmith-desktop`.
/// No resolvable home (`CODESMITH_HOME` unset, no `$HOME`) leaves a relative
/// candidate: `is_file` rejects it and the launch fails loud with the
/// candidates listed.
fn codesmith_home_app() -> PathBuf {
    codesmith_config::codesmith_home()
        .unwrap_or_default()
        .join("desktop")
        .join("codesmith-desktop")
}

/// The `codesmith ui` single-instance lock: `<codesmith home>/desktop/ui.lock`,
/// beside the shell's own state files.
fn ui_lock_path() -> Result<PathBuf> {
    Ok(codesmith_config::codesmith_home()?
        .join("desktop")
        .join("ui.lock"))
}

/// Open the single-instance lock file and wrap it; the caller takes
/// `try_write` and holds the guard for the whole run. An OS advisory lock
/// (fd-lock, the settings lock's primitive): the kernel releases it when the
/// holder dies, so a shell killed outright leaves no stale lock to refuse the
/// next launch. Contention surfaces as `ErrorKind::WouldBlock`.
async fn open_ui_lock(path: &Path) -> Result<fd_lock::RwLock<std::fs::File>> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("create the desktop lock directory {}", parent.display()))?;
    }
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .await
        .with_context(|| format!("open the `codesmith ui` lock {}", path.display()))?
        .into_std()
        .await;
    Ok(fd_lock::RwLock::new(file))
}

/// Start the desktop app and exit the CLI.
///
/// `codesmith_path` (from `[desktop] codesmith_path`, or this binary) tells
/// the app which backend to spawn; the app also discovers `codesmith` on
/// PATH on its own.
pub fn launch_desktop(app: &Path, codesmith_path: Option<&Path>) -> Result<()> {
    let mut command = Command::new(app);
    if let Some(path) = codesmith_path {
        command.env("CODESMITH_DESKTOP_CODESMITH", path);
    }
    command
        .stdin(Stdio::null())
        .spawn()
        .with_context(|| format!("spawn desktop app {}", app.display()))?;
    Ok(())
}

/// The REPL-entry hook: run the desktop when resolved, otherwise return.
pub fn maybe_launch_desktop(preset: &str, config: &Config) -> Result<()> {
    let decision = resolve_desktop_launch(preset, config, |path| path.is_file());
    match decision {
        DesktopLaunch::Run { app } => {
            // Default the backend to this very binary so the app spawns the
            // codesmith that launched it; an explicit path wins.
            let codesmith_path = config
                .desktop
                .as_ref()
                .and_then(|d| d.codesmith_path.as_deref())
                .map(PathBuf::from)
                .or_else(|| std::env::current_exe().ok());
            launch_desktop(&app, codesmith_path.as_deref())?;
            eprintln!(
                "codesmith: preset 'all' — desktop app started ({}); terminal REPL skipped",
                app.display()
            );
            std::process::exit(0);
        }
        DesktopLaunch::Skip(reason) => {
            tracing::debug!(reason, "desktop UI not launched");
            Ok(())
        }
        DesktopLaunch::Fail(message) => bail!(message),
    }
}

// === `codesmith ui` — the shell launcher ====================================

/// The dev stack's vite port (desktop/ui/vite.config.ts `server.port`; the
/// Tauri shell's `devUrl` points here too).
const DEV_UI_PORT: u16 = 1420;

/// Walk up from `start` to the checkout root owning
/// `desktop/src-tauri/tauri.conf.json`; `None` outside a checkout.
fn find_repo_root(start: PathBuf) -> Option<PathBuf> {
    let mut dir = start;
    loop {
        if dir
            .join("desktop")
            .join("src-tauri")
            .join("tauri.conf.json")
            .is_file()
        {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Whether something already accepts connections on the dev UI port. A bare
/// TCP probe: whatever answers is assumed to be vite (see known limitations).
async fn port_serving(port: u16) -> bool {
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_ok()
}

/// Extra `cargo run` arguments per mode. Bundled mode turns on the `tauri`
/// crate's `custom-protocol` feature — the one switch its build script reads
/// (`dev = !custom_protocol`; the debug/release profile plays no part) to
/// stop loading `devUrl` and embed `frontendDist` instead — and builds
/// release: the shell is not what a daily debug loop rebuilds, the backend
/// is. Dev mode adds nothing: the debug shell loads from vite.
fn shell_cargo_args(dev: bool) -> Vec<&'static str> {
    if dev {
        Vec::new()
    } else {
        vec!["--release", "--features", "tauri/custom-protocol"]
    }
}

/// Where bundled mode's shell lands: cargo's default target directory of the
/// standalone `desktop/src-tauri` crate.
fn shell_release_binary(repo: &Path) -> PathBuf {
    repo.join("desktop")
        .join("src-tauri")
        .join("target")
        .join("release")
        .join("codesmith-desktop")
}

async fn mtime(path: &Path) -> Option<std::time::SystemTime> {
    tokio::fs::metadata(path).await.ok()?.modified().ok()
}

/// Make sure `desktop/ui/dist` exists and that the shell about to run embeds
/// the current one.
///
/// tauri-build emits no `rerun-if-changed` for `frontendDist` and the shell
/// embeds it at macro expansion, so a rebuilt dist on its own leaves a
/// compiled shell serving the old UI. `vite build` rewrites `index.html`
/// every run: its mtime against the shell binary's decides. A newer dist
/// means a stale shell — `cargo clean -p` that one crate (the tauri
/// dependency build stays cached) so the `cargo run` that follows recompiles
/// it. A missing dist is built first; a missing shell is simply compiled.
async fn prepare_bundled_dist(ui_dir: &Path, repo: &Path) -> Result<()> {
    let index = ui_dir.join("dist").join("index.html");
    if mtime(&index).await.is_none() {
        println!("codesmith ui: desktop/ui/dist is missing — pnpm build first");
        ensure_node_modules(ui_dir).await?;
        pnpm(ui_dir, &["build"]).await?;
    }
    let shell = shell_release_binary(repo);
    match (mtime(&index).await, mtime(&shell).await) {
        (Some(dist), Some(binary)) if dist > binary => {
            println!(
                "codesmith ui: desktop/ui/dist is newer than the shell — recompiling the shell to re-embed it"
            );
            let manifest = repo.join("desktop").join("src-tauri").join("Cargo.toml");
            let clean = tokio::process::Command::new("cargo")
                .args([
                    "clean",
                    "-p",
                    "codesmith-desktop",
                    "--release",
                    "--manifest-path",
                ])
                .arg(&manifest)
                .stdin(Stdio::null())
                .status()
                .await
                .with_context(|| {
                    format!("cargo clean -p codesmith-desktop {}", manifest.display())
                })?;
            if !clean.success() {
                bail!("cargo clean -p codesmith-desktop failed with {clean}");
            }
        }
        (_, None) => {
            println!("codesmith ui: no release shell yet — the first build takes a few minutes")
        }
        _ => {}
    }
    Ok(())
}

/// `codesmith ui` — start the desktop shell from the enclosing checkout and
/// stay in the foreground. The backend binary is `[desktop] codesmith_path`,
/// else this very binary (the same precedence the preset-`all` launch uses).
///
/// Bundled (default): the shell embeds `desktop/ui/dist` (see
/// `prepare_bundled_dist`) and cargo runs it in release with
/// `tauri/custom-protocol`; nothing serves :1420. `--dev`: vite on :1420
/// (spawned unless something already serves there — the two-terminal habit
/// keeps working) plus the debug shell loading from it. A vite process this
/// command started is killed when the shell exits; one it reused is left
/// alone. Ctrl-C in the terminal reaches everything spawned here (they share
/// the foreground process group).
pub async fn run_ui(config: &Config, dev: bool) -> Result<()> {
    // Single-instance, taken before any build or vite work: a second
    // `codes ui` (either mode) refuses here instead of opening a shell that
    // spawns a backend and then dies on the bridge port. Held to the end of
    // the run — the guard unlocks on drop, and a process that dies any other
    // way has the kernel release the lock.
    let lock_path = ui_lock_path()?;
    let mut lock = open_ui_lock(&lock_path).await?;
    let _held = lock.try_write().map_err(|err| match err.kind() {
        ErrorKind::WouldBlock => anyhow!(
            "another `codesmith ui` is already running — the desktop shell is single-instance \
             (lock {}); switch to that window or quit it first",
            lock_path.display()
        ),
        _ => anyhow::Error::new(err).context(format!("lock {}", lock_path.display())),
    })?;
    let cwd = std::env::current_dir().context("read the current directory")?;
    let repo = find_repo_root(cwd).with_context(|| {
        "codesmith ui runs the desktop shell and needs a CodeSmith checkout \
         (it looks for desktop/src-tauri walking up from the current directory). \
         Run it from inside the repository, or see docs/DESKTOP.md; an \
         installed app opens with preset `all` instead."
    })?;
    let ui_dir = repo.join("desktop").join("ui");

    let mut vite = None;
    if dev {
        if port_serving(DEV_UI_PORT).await {
            println!("codesmith ui: :{DEV_UI_PORT} already serving — reusing it");
        } else {
            vite = Some(start_vite(&ui_dir).await?);
        }
    } else {
        prepare_bundled_dist(&ui_dir, &repo).await?;
    }

    let codesmith_path = config
        .desktop
        .as_ref()
        .and_then(|d| d.codesmith_path.as_deref())
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .context("resolve the codesmith binary for the desktop backend")?;
    let tauri_manifest = repo.join("desktop").join("src-tauri").join("Cargo.toml");
    let mode = if dev { "dev" } else { "bundled" };
    println!(
        "codesmith ui: starting the desktop shell ({mode}; backend {})",
        codesmith_path.display()
    );
    // Foreground with inherited stdio: the shell's and backend's logs belong
    // in this terminal, and the exit code is the command's.
    let status = tokio::process::Command::new("cargo")
        .arg("run")
        .arg("--manifest-path")
        .arg(&tauri_manifest)
        .args(shell_cargo_args(dev))
        .env("CODESMITH_DESKTOP_CODESMITH", &codesmith_path)
        .status()
        .await
        .with_context(|| format!("cargo run {}", tauri_manifest.display()))?;

    if let Some(child) = vite.as_mut() {
        let _ = child.start_kill();
    }
    if !status.success() {
        bail!("desktop shell exited with {status}");
    }
    Ok(())
}

/// `pnpm install` when `desktop/ui` has no node_modules — every pnpm entry
/// point used here (`run stage`, `build`, vite itself) needs them.
async fn ensure_node_modules(ui_dir: &Path) -> Result<()> {
    if ui_dir
        .join("node_modules")
        .join(".bin")
        .join("vite")
        .exists()
    {
        return Ok(());
    }
    println!("codesmith ui: desktop/ui has no node_modules — pnpm install first");
    pnpm(ui_dir, &["install"]).await
}

/// `pnpm --dir <ui_dir> <args…>` to completion, stdin closed; a non-zero
/// exit fails loud with the desktop docs as the pointer.
async fn pnpm(ui_dir: &Path, args: &[&str]) -> Result<()> {
    let status = tokio::process::Command::new("pnpm")
        .arg("--dir")
        .arg(ui_dir)
        .args(args)
        .stdin(Stdio::null())
        .status()
        .await
        .with_context(|| format!("pnpm {} in {}", args.join(" "), ui_dir.display()))?;
    if !status.success() {
        bail!(
            "pnpm {} failed with {status} — see docs/DESKTOP.md",
            args.join(" ")
        );
    }
    Ok(())
}

/// Run the two halves of `desktop/ui`'s `dev` script — `pnpm run stage`,
/// then vite — (installing first when node_modules is absent) and wait until
/// :1420 answers or the child dies.
///
/// vite is this command's own child, not a grandchild behind `pnpm dev`: the
/// kill handle reaches a wrapper's process only, and killing the wrapper left
/// vite serving :1420 as an orphan. `node_modules/vite/bin/vite.js` is
/// vite's entry; it resolves because vite is a direct dependency of
/// `desktop/ui` (pnpm exposes only direct dependencies at that depth).
async fn start_vite(ui_dir: &Path) -> Result<tokio::process::Child> {
    ensure_node_modules(ui_dir).await?;
    pnpm(ui_dir, &["run", "stage"]).await?;
    // kill_on_drop is the secondary cleanup for unusual exit paths; the
    // normal one is the explicit start_kill after the shell exits.
    let mut child = tokio::process::Command::new("node")
        .arg(
            ui_dir
                .join("node_modules")
                .join("vite")
                .join("bin")
                .join("vite.js"),
        )
        .current_dir(ui_dir)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawn vite in {}", ui_dir.display()))?;
    println!("codesmith ui: vite starting on :{DEV_UI_PORT}");
    // 50ms steps: vite answers in ~200ms, and a coarser poll made every
    // launch wait a whole extra tick for it. Same 30s budget.
    for _ in 0..600 {
        if port_serving(DEV_UI_PORT).await {
            return Ok(child);
        }
        if let Some(status) = child.try_wait()? {
            bail!("vite exited before serving ({status})");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = child.start_kill();
    bail!("vite did not serve on :{DEV_UI_PORT} within 30s");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DesktopConfig;

    fn config_with(desktop: Option<DesktopConfig>) -> Config {
        Config {
            desktop,
            ..Config::default()
        }
    }

    #[test]
    fn launch_runs_when_preset_all_and_app_exists() {
        let exists = |p: &Path| p == Path::new("/apps/codesmith-desktop");
        let config = config_with(Some(DesktopConfig {
            app_path: Some("/apps/codesmith-desktop".into()),
            ..DesktopConfig::default()
        }));
        assert_eq!(
            resolve_desktop_launch("all", &config, exists),
            DesktopLaunch::Run {
                app: PathBuf::from("/apps/codesmith-desktop")
            }
        );
    }

    #[test]
    fn launch_skips_when_disabled() {
        let config = config_with(Some(DesktopConfig {
            enabled: Some(false),
            app_path: Some("/apps/codesmith-desktop".into()),
            ..DesktopConfig::default()
        }));
        assert_eq!(
            resolve_desktop_launch("all", &config, |_| true),
            DesktopLaunch::Skip("[desktop] enabled = false")
        );
    }

    #[test]
    fn launch_skips_when_preset_is_not_all() {
        let config = config_with(None);
        assert_eq!(
            resolve_desktop_launch("full", &config, |_| true),
            DesktopLaunch::Skip("resolved preset is not 'all'")
        );
    }

    #[test]
    fn launch_fails_loud_when_app_missing() {
        let config = config_with(None);
        let decision = resolve_desktop_launch("all", &config, |_| false);
        match decision {
            DesktopLaunch::Fail(message) => {
                assert!(message.contains("preset 'all' opens the CodeSmith desktop UI"));
                assert!(message.contains("cargo tauri build"));
                assert!(message.contains("[desktop] enabled = false"));
            }
            other => panic!("expected Fail, got {other:?}"),
        }
    }

    /// The agreed default: `codes ui` embeds the built dist — no vite, no
    /// esbuild — which is the tauri `custom-protocol` feature and a release
    /// profile; `--dev` is the only way back to the dev stack.
    #[test]
    fn bundled_is_the_default_and_dev_is_opt_in() {
        assert_eq!(
            shell_cargo_args(false),
            vec!["--release", "--features", "tauri/custom-protocol"]
        );
        assert!(shell_cargo_args(true).is_empty());
    }

    /// `codes ui` is single-instance: a second opener of the lock file is
    /// refused with the contention kind `run_ui` reports as "already
    /// running", and the lock leaves with its holder — a shell killed outright
    /// must not leave a stale lock that refuses the next launch.
    #[tokio::test]
    async fn the_ui_lock_admits_one_holder_and_leaves_with_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("desktop").join("ui.lock");
        let mut first = open_ui_lock(&path).await.expect("open the lock");
        let held = first.try_write().expect("the first holder takes the lock");
        let mut second = open_ui_lock(&path).await.expect("open the lock again");
        let refused = second
            .try_write()
            .expect_err("a second holder is refused while the first lives");
        assert_eq!(refused.kind(), ErrorKind::WouldBlock);
        drop(held);
        drop(first);
        let mut third = open_ui_lock(&path)
            .await
            .expect("open the lock after release");
        let _free = third
            .try_write()
            .expect("the lock is free again once its holder is gone");
    }

    #[test]
    fn find_repo_root_walks_up_to_the_checkout() {
        let root = std::env::temp_dir().join(format!("csm-repo-{}", std::process::id()));
        let marker = root
            .join("desktop")
            .join("src-tauri")
            .join("tauri.conf.json");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "{}").unwrap();
        assert_eq!(find_repo_root(root.clone()), Some(root.clone()));
        assert_eq!(
            find_repo_root(root.join("crates").join("cli").join("src")),
            Some(root.clone())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_repo_root_finds_nothing_outside_a_checkout() {
        let elsewhere = std::env::temp_dir().join(format!("csm-empty-{}", std::process::id()));
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert_eq!(find_repo_root(elsewhere.clone()), None);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }
}
