//! CodeSmith Desktop — Tauri shell.
//!
//! Owns the backend child process (`codesmith serve --http`) and the client
//! RPC bridge on 127.0.0.1:1421 that the vendored client UI talks to.
//!
//! Known limitations (see docs/DESKTOP.md):
//! the bundled UI is a vendored, mechanically rebranded copy of the upstream
//! client; it is synced by desktop/scripts/vendor_client.py, not tracked
//! live; the backend is taken down on every exit Tauri reports (`RunEvent::
//! Exit`) — a shell killed outright (Force Quit, SIGKILL) reports nothing
//! and its backend outlives it.

mod host;

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use tauri::Manager;

use host::log::dlog;
use host::{HostState, SharedHost, serve_bridge};

/// The bridge's working directory: the directory the shell was started from,
/// which every default reads — a terminal panel's shells, a new thread's
/// workspace, the implicit default workspace, the client's `home`. A
/// Finder/Dock launch starts at `/` (launchd's cwd), which is no directory to
/// default anything to, so the home directory stands in, as any macOS app's
/// current folder does; the filesystem root is never the answer (`codes ui`
/// from `/` included — `host::files::openable_roots` drops it from the fence
/// regardless).
fn bridge_cwd(cwd: PathBuf, home: Option<PathBuf>) -> PathBuf {
    if cwd.parent().is_some() {
        return cwd;
    }
    home.unwrap_or(cwd)
}

/// The live backend, published by the setup task once it is healthy and read
/// by the exit hook below. The bridge task owns its own `Arc<HostState>`, so
/// the hook reaches the child through managed state instead — Tauri ends
/// `run` with `std::process::exit`, which runs no destructors, so without
/// the hook `kill_on_drop` never fired on Cmd+Q and every launch left an
/// orphaned `serve --http` behind.
#[derive(Default)]
struct BackendHandle(StdMutex<Option<SharedHost>>);

impl BackendHandle {
    fn publish(&self, host: SharedHost) {
        *self.lock() = Some(host);
    }

    /// Kill the published backend, if any. A poisoned lock still kills;
    /// nothing on the way out may skip it.
    fn shutdown(&self) {
        if let Some(host) = self.lock().take() {
            host.backend.shutdown();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<SharedHost>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The macOS Dock icon for dev runs (`codesmith ui`, bare `cargo run`): an
/// unbundled binary otherwise shows the generic executable icon. The packed
/// `.app` carries `icons/icon.icns` and shows it anyway, so re-setting the
/// same art at startup is harmless there. Soft-fail: a broken icon asset
/// must not take the shell down.
#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::AnyThread;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let png = include_bytes!("../icons/icon.png");
    // Safety: pointer/length FFI over the embedded bytes.
    let data = unsafe { NSData::dataWithBytes_length(png.as_ptr().cast(), png.len()) };
    let Some(marker) = objc2::MainThreadMarker::new() else {
        dlog!("codesmith desktop: setup off the main thread; Dock icon not set");
        return;
    };
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        dlog!("codesmith desktop: icons/icon.png did not decode; Dock keeps the default icon");
        return;
    };
    // Safety: the tauri setup hook runs on the main thread, which
    // sharedApplication requires.
    unsafe { NSApplication::sharedApplication(marker).setApplicationIconImage(Some(&image)) };
}

/// Bridge port; overridable for parallel dev instances.
const BRIDGE_PORT: u16 = 1421;

/// The bridge port: the documented dev override
/// `CODESMITH_DESKTOP_BRIDGE_PORT`, else the default. An unusable value is an
/// error, never a silent fallback (a typo collided with the default instance;
/// `0` bound an ephemeral port the page can never reach).
fn bridge_port(value: Option<&str>) -> Result<u16, String> {
    match value {
        None => Ok(BRIDGE_PORT),
        Some(value) => value
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| format!("CODESMITH_DESKTOP_BRIDGE_PORT={value:?} is not a usable port")),
    }
}

/// Map the webview's published theme source (`html[data-ds-theme-source]`) to
/// the native window theme: `light`/`dark` force the appearance, `system`/none
/// clear the override so the window follows macOS again. Any other value is a
/// protocol error, never a silent fallback.
fn window_theme(theme: Option<&str>) -> Result<Option<tauri::Theme>, String> {
    match theme {
        Some("dark") => Ok(Some(tauri::Theme::Dark)),
        Some("light") => Ok(Some(tauri::Theme::Light)),
        Some("system") | None => Ok(None),
        Some(other) => Err(format!("unknown window theme {other:?}")),
    }
}

/// Sync the native window appearance (the macOS title bar's text and traffic
/// lights) with the resolved UI theme. The vendored theme presenter already
/// projects the palette into CSS, but the title bar follows the app's
/// NSAppearance, which keeps following the OS until this override lands — a
/// dark UI under a light OS otherwise showed a white title bar beside the dark
/// page. The bar's own color is `set_window_background`'s.
#[tauri::command]
fn set_window_theme(window: tauri::WebviewWindow, theme: Option<String>) -> Result<(), String> {
    window
        .set_theme(window_theme(theme.as_deref())?)
        .map_err(|err| err.to_string())
}

/// Paint the window background — what the macOS title bar shows through
/// `titleBarStyle: Transparent` (tauri.conf.json) — with the page's resolved
/// background as `[r, g, b]`; `None` returns to the system color. The
/// appearance sync above only picks light or dark: an opaque native title bar
/// is AppKit's material and ignores `NSWindow.backgroundColor` (verified on
/// macOS 14), so a tinted palette — Solarized Light's cream, Catppuccin Mocha —
/// never reached it and every theme but the system grays showed a seam along
/// the top edge. The window alone: the webview paints its own page, and
/// `WebviewWindow`'s variant would also drive wry's private `drawsBackground`
/// key on it.
#[tauri::command]
fn set_window_background(window: tauri::Window, rgb: Option<[u8; 3]>) -> Result<(), String> {
    window
        .set_background_color(rgb.map(|[r, g, b]| tauri::window::Color(r, g, b, 255)))
        .map_err(|err| err.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // The native directory picker (`directoryPicker/pick`) uses the
        // dialog plugin's folder chooser; the bridge holds the AppHandle.
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            set_window_theme,
            set_window_background
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            set_dock_icon();
            let codesmith_path = std::env::var_os("CODESMITH_DESKTOP_CODESMITH").map(PathBuf::from);
            let port = match bridge_port(
                std::env::var("CODESMITH_DESKTOP_BRIDGE_PORT")
                    .ok()
                    .as_deref(),
            ) {
                Ok(port) => port,
                Err(err) => {
                    // Fail loud at load: a self-contained misconfiguration.
                    dlog!("codesmith desktop: {err}");
                    std::process::exit(1);
                }
            };
            // The UI reads this global to reach the bridge, so an env-pinned
            // port reaches the webview instead of being silently ignored.
            let inject = format!("window.__CODESMITH_BRIDGE_PORT__ = {port};");
            // The window opts out of Tauri's native drag-drop
            // (`dragDropEnabled: false` in tauri.conf.json). wry's handler
            // claims every drag session on macOS — HTML5 drags that start
            // inside the webview included — so the sidebar's row reordering
            // never saw dragover/drop. Finder drops now reach the composer as
            // ordinary HTML5 drops: files upload, folders are refused (a
            // webview File carries no host path to cite).
            if let Some(webview) = app.get_webview_window("main") {
                let _ = webview.eval(&inject);
            }
            let app_handle = app.handle().clone();
            app.manage(BackendHandle::default());
            tauri::async_runtime::spawn(async move {
                match host::codesmith::CodesmithProcess::spawn(codesmith_path.as_ref()).await {
                    Ok(backend) => {
                        // `app_handle` moves into the host; the state lookup
                        // keeps its own clone.
                        let state_handle = app_handle.clone();
                        let host = Arc::new(HostState {
                            backend,
                            app_handle: Some(app_handle),
                            cwd: bridge_cwd(
                                std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                                dirs::home_dir(),
                            ),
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
                        });
                        state_handle.state::<BackendHandle>().publish(host.clone());
                        if let Err(err) = serve_bridge(host, port).await {
                            dlog!("codesmith desktop: bridge failed: {err:#}");
                            // Nothing is left to serve: a window that stayed
                            // open would silently drive whichever process owns
                            // the port (a second instance), or fall into the
                            // offline stubs.
                            dlog!("codesmith desktop: exiting (bridge unavailable)");
                            // `process::exit` runs no destructors: the healthy
                            // backend goes down explicitly on the way out.
                            state_handle.state::<BackendHandle>().shutdown();
                            std::process::exit(1);
                        }
                    }
                    Err(err) => {
                        dlog!("codesmith desktop: backend spawn failed: {err:#}");
                        // Fail loud in the window too — a UI without its
                        // backend is a demo, not the product.
                        dlog!("codesmith desktop: exiting (backend unavailable)");
                        std::process::exit(1);
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|handle, event| {
            // `run` never returns: Tauri ends it with `std::process::exit`,
            // running no destructors, so `kill_on_drop` alone never fired on
            // Cmd+Q / Dock Quit. `Exit` is the last callback before that —
            // the one place the backend can be taken down.
            if let tauri::RunEvent::Exit = event {
                handle.state::<BackendHandle>().shutdown();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Found in the desktop: an unusable `CODESMITH_DESKTOP_BRIDGE_PORT` fell
    /// back to the default port without a word, and `0` bound an ephemeral
    /// port the page can never reach.
    #[test]
    fn the_bridge_port_override_must_be_a_usable_port() {
        assert_eq!(bridge_port(None), Ok(BRIDGE_PORT));
        assert_eq!(bridge_port(Some("2421")), Ok(2421));
        for bad in ["1421x", "1421 ", "", "0", "70000"] {
            assert!(bridge_port(Some(bad)).is_err(), "{bad:?}");
        }
    }

    /// Found in the desktop: a Finder launch's cwd is `/`, and every default
    /// that reads the bridge cwd — a terminal's shell, a new thread's
    /// workspace, the implicit default workspace, the client's `home` —
    /// pointed at the filesystem root.
    #[test]
    fn the_filesystem_root_cwd_gives_way_to_home() {
        let home = Some(PathBuf::from("/Users/someone"));
        assert_eq!(
            bridge_cwd(PathBuf::from("/"), home.clone()),
            PathBuf::from("/Users/someone")
        );
        // No home to stand in: the cwd stands, and the fence drops it.
        assert_eq!(bridge_cwd(PathBuf::from("/"), None), PathBuf::from("/"));
        // A real launch directory is kept as-is.
        assert_eq!(
            bridge_cwd(PathBuf::from("/repo"), home),
            PathBuf::from("/repo")
        );
    }

    #[test]
    fn the_window_theme_maps_ui_sources_and_rejects_unknown() {
        assert_eq!(window_theme(Some("dark")), Ok(Some(tauri::Theme::Dark)));
        assert_eq!(window_theme(Some("light")), Ok(Some(tauri::Theme::Light)));
        assert_eq!(window_theme(Some("system")), Ok(None));
        assert_eq!(window_theme(None), Ok(None));
        assert!(window_theme(Some("midnight")).is_err());
    }
}
