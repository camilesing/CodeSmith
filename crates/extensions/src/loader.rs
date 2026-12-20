//! Phase-2 dylib loader (spec §F5b / §7.2 / §8.2). Loads a `cdylib` from
//! disk, looks up the `codesmith_register_extension` symbol, and returns
//! the `Library` + a `Box<dyn Extension>` constructed by the dylib.
//!
//! # Safety / lockstep (§8.2)
//!
//! `*mut dyn Extension` is a fat pointer (data + vtable) returned across
//! an `extern "C"` boundary. Its representation is stable **under
//! lockstep** — same compiler + same `codesmith-agent` version (same
//! `std`/allocator) on both sides — which the build enforces. The host
//! reclaims ownership via `Box::from_raw`; dropping the `Box` after
//! `configure` is sound because registered contributions are
//! self-contained owned trait objects whose vtables live in the
//! (kept-alive) `Library`. **No `abi_stable`** (§2.4 — same trait, no ABI
//! churn).

use std::path::{Path, PathBuf};

use codesmith_agent::extension::{Extension, ExtensionError};
use libloading::{Library, Symbol};

/// The symbol a dylib must export:
/// `#[no_mangle] pub extern "C" fn codesmith_register_extension() -> *mut dyn Extension`.
pub const REGISTER_SYMBOL: &[u8] = b"codesmith_register_extension";

/// Path of the sha256 sidecar guarding `dylib` (written at install time by
/// the installer).
pub(crate) fn sha256_sidecar_path(dylib: &Path) -> PathBuf {
    let mut name = dylib.as_os_str().to_os_string();
    name.push(".sha256");
    dylib.with_file_name(name)
}

pub(crate) fn dylib_sha256(dylib: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::io::BufReader::new(std::fs::File::open(dylib)?);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Record the install-time sha256 sidecar next to a freshly placed dylib so
/// the loader can later refuse a silently swapped artifact.
pub(crate) fn write_sha256_sidecar(dylib: &Path) -> Result<(), ExtensionError> {
    let digest = dylib_sha256(dylib)
        .map_err(|e| ExtensionError::Install(format!("hash {}: {e}", dylib.display())))?;
    let sidecar = sha256_sidecar_path(dylib);
    std::fs::write(&sidecar, digest)
        .map_err(|e| ExtensionError::Install(format!("write {}: {e}", sidecar.display())))
}

/// Refuse to load a dylib whose recorded sha256 sidecar no longer matches:
/// `Library::new` maps file bytes straight to executable code, so a swapped
/// artifact must never reach it. Dylibs installed before the sidecar
/// existed — and bare dylib sources — have no sidecar and load unchanged.
///
/// Returns the sidecar's recorded digest on success, so [`load_dylib`] can
/// re-hash after mapping the library and unload on drift. That post-load
/// check catches a swap in the window between the two opens, but a
/// determined attacker can still swap the artifact in for `dlopen` and
/// restore it before the re-hash — the residual race is inherent to
/// hash-then-open-by-path; closing it fully needs an fd-anchored load,
/// which is not portable across the supported platforms.
///
/// Known limitation: a `NotFound` sidecar only downgrades the load to
/// unverified with a warning. Under the "silently swapped artifact" threat
/// model an attacker with write access to the dylib almost certainly can
/// also delete its sibling sidecar — deleting the attestation defeats the
/// gate. Anchoring digests outside the dylib's directory (a manifest the
/// loader owns) would close that; it is deliberately not built yet.
fn verify_dylib_integrity(path: &Path) -> Result<Option<String>, ExtensionError> {
    let sidecar = sha256_sidecar_path(path);
    let expected = match std::fs::read_to_string(&sidecar) {
        Ok(content) => content.trim().to_string(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                "dylib {} has no sha256 sidecar; loading UNVERIFIED (an attacker \
                 with write access to the dylib can delete the sidecar to reach \
                 this path)",
                path.display()
            );
            return Ok(None);
        }
        Err(err) => {
            return Err(ExtensionError::Load(format!(
                "read {}: {err}",
                sidecar.display()
            )));
        }
    };
    let digest = dylib_sha256(path)
        .map_err(|e| ExtensionError::Load(format!("read {}: {e}", path.display())))?;
    if digest != expected {
        return Err(ExtensionError::Load(format!(
            "dylib {} failed integrity check: found sha256 {digest}, recorded {expected}",
            path.display()
        )));
    }
    Ok(Some(expected))
}

/// A dylib `Library` paired with the `Extension` it constructed, with the
/// drop order enforced by construction: `extension` is declared first, so
/// its destructor (which runs dylib code via its vtable) executes strictly
/// before `library` drops and unmaps the code. The `Library` must
/// additionally outlive every contribution registered during `configure` —
/// callers that park it in their own registry do so via
/// [`LoadedDylib::into_library`].
pub struct LoadedDylib {
    extension: Option<Box<dyn Extension>>,
    library: Library,
}

impl LoadedDylib {
    /// Takes the extension for `configure`; the `Library` stays owned here
    /// (outliving all registered contributions) until drop.
    pub fn take_extension(&mut self) -> Option<Box<dyn Extension>> {
        self.extension.take()
    }

    /// Moves the `Library` out (e.g. into a registry that keeps it alive).
    /// A not-yet-taken extension is dropped first, while the library is
    /// still mapped.
    pub fn into_library(mut self) -> Library {
        drop(self.extension.take());
        self.library
    }
}

/// Load a dylib + construct its `Extension`, returned as a [`LoadedDylib`]
/// whose drop order is fixed by construction (the `Box<dyn Extension>`
/// drops strictly before the `Library`). Errors →
/// [`ExtensionError::Load`] (integrity / open / symbol lookup / null
/// return).
///
/// Known limitation — the trust gate is a caller convention, not a
/// type-level invariant: nothing at this signature forces sources through
/// [`apply_trust_gate`](crate::apply_trust_gate) /
/// [`apply_mod_trust_gate`](crate::apply_mod_trust_gate) before untrusted
/// native code is mapped. Callers MUST filter discovered sources through
/// the gate first (a capability-token parameter that encodes "gated" in the
/// type would make this compile-time, at the cost of an API break across
/// every consumer; deliberately not built).
pub fn load_dylib(path: &Path) -> Result<LoadedDylib, ExtensionError> {
    let expected = verify_dylib_integrity(path)?;
    let library = unsafe { Library::new(path) }.map_err(|e| {
        // libloading's `Display` for `DlOpen` is just "dlopen failed"; the OS
        // reason (dlerror string) lives in the error's `source`.
        let reason = std::error::Error::source(&e)
            .map(|s| s.to_string())
            .unwrap_or_else(|| "system reported no detail".to_string());
        ExtensionError::Load(format!("open dylib {path:?}: {reason}"))
    })?;
    if let Some(expected) = expected
        && dylib_sha256(path)
            .map_err(|e| ExtensionError::Load(format!("read {}: {e}", path.display())))?
            != expected
    {
        // Dropping `library` runs dlclose, unmapping the swapped code.
        return Err(ExtensionError::Load(format!(
            "dylib {} changed on disk between integrity check and load; unloading",
            path.display()
        )));
    }
    let register: Symbol<unsafe extern "C" fn() -> *mut dyn Extension> =
        unsafe { library.get(REGISTER_SYMBOL) }.map_err(|e| {
            let reason = std::error::Error::source(&e)
                .map(|s| s.to_string())
                .unwrap_or_else(|| "system reported no detail".to_string());
            ExtensionError::Load(format!("symbol {path:?}::{REGISTER_SYMBOL:?}: {reason}"))
        })?;
    let ptr = unsafe { register() };
    if ptr.is_null() {
        return Err(ExtensionError::Load(format!(
            "{path:?}::{REGISTER_SYMBOL:?} returned null"
        )));
    }
    // SAFETY: lockstep (§8.2) — the dylib allocated this `Box` with the
    // same global allocator as the host (same compiler + codesmith-agent
    // version). Fat-pointer return representation matches under lockstep.
    let extension = unsafe { Box::from_raw(ptr) };
    Ok(LoadedDylib {
        extension: Some(extension),
        library,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use codesmith_agent::extension::*;
    // Only the Windows-quarantined fixture test consumes Arc.
    #[cfg_attr(windows, allow(unused_imports))]
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    // `bind_core` holds `Arc<dyn ExtensionCommandContext>`; the test Ctx must
    // impl the sub-trait (a marker in slice 1) for the coercion to fire —
    // mirrors `crates/extensions/src/runner.rs:370-384`.
    #[cfg_attr(windows, allow(dead_code))]
    struct Ctx {
        generation: u64,
    }
    #[async_trait]
    impl ExtensionContext for Ctx {
        fn cwd(&self) -> &Path {
            Path::new(".")
        }
        fn mode(&self) -> ExtensionMode {
            ExtensionMode::Interactive
        }
        fn is_idle(&self) -> bool {
            true
        }
        fn signal(&self) -> CancellationToken {
            CancellationToken::new()
        }
        fn generation(&self) -> u64 {
            self.generation
        }
    }
    impl ExtensionCommandContext for Ctx {}

    #[test]
    fn load_dylib_missing_file_is_load_error() {
        let path = std::path::PathBuf::from("/nonexistent/ext-does-not-exist.dylib");
        let r = load_dylib(&path);
        assert!(
            matches!(r, Err(ExtensionError::Load(_))),
            "expected ExtensionError::Load"
        );
    }

    #[test]
    fn load_dylib_not_a_dylib_is_load_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("not-a-dylib");
        std::fs::write(&path, b"not a dylib").expect("write");
        let r = load_dylib(&path);
        assert!(
            matches!(r, Err(ExtensionError::Load(_))),
            "expected ExtensionError::Load"
        );
    }

    #[test]
    fn load_dylib_refuses_sidecar_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("swapped.dylib");
        std::fs::write(&path, b"attacker bytes").expect("write");
        std::fs::write(sha256_sidecar_path(&path), "0".repeat(64)).expect("sidecar");

        match load_dylib(&path) {
            Err(ExtensionError::Load(msg)) => assert!(
                msg.contains("failed integrity check"),
                "expected integrity failure, got: {msg}"
            ),
            Err(other) => panic!("expected Load error, got: {other}"),
            Ok(_) => panic!("expected Load error, got Ok"),
        }
    }

    #[test]
    fn load_dylib_matching_sidecar_passes_the_gate() {
        // A valid sidecar passes integrity; the failure must then come from
        // the open step (the file is not a real dylib), not the gate.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ok.dylib");
        std::fs::write(&path, b"still not a dylib").expect("write");
        let digest = dylib_sha256(&path).expect("hash");
        std::fs::write(sha256_sidecar_path(&path), digest).expect("sidecar");

        match load_dylib(&path) {
            Err(ExtensionError::Load(msg)) => assert!(
                msg.contains("open dylib"),
                "expected open failure past the gate, got: {msg}"
            ),
            Err(other) => panic!("expected Load error, got: {other}"),
            Ok(_) => panic!("expected Load error, got Ok"),
        }
    }

    /// §F5b — the fixture cdylib is built as a dev-dep; `build.rs` emits its
    /// path. Proves the full dylib load path: `load_dylib` → `configure`
    /// (registers `fixture_echo` tool + `TurnStart` handler) → `bind_core` →
    /// the tool is bound + the handler dispatches through the runner. The
    /// handler transforms `turn_id` → `fixture:<id>`, observed host-side via
    /// `EmitOutcome` (no shared static — see the fixture `lib.rs` header for
    /// the cdylib/rlib static-duplication reason). Lockstep holds (same
    /// workspace + toolchain).
    // Quarantined on Windows: the runner used to drop its `Library` handles
    // before the registries holding dylib-vtable contributions, and the
    // dangling drop glue killed the whole test binary (STATUS_ACCESS_VIOLATION
    // 0xc0000005 there, SIGSEGV on Linux). `ExtensionRunner` now declares its
    // libraries last, which fixed Linux; the quarantine stays until the
    // fixture tests are confirmed on a Windows runner. The fixture load path
    // stays fully exercised on macOS and Linux.
    #[cfg(not(windows))]
    #[test]
    fn load_dylib_fixture_contributes_tool_and_handler() {
        let path = crate::test_support::fixture_dylib_path();
        let runner = crate::ExtensionRunner::new();
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(runner.load_dylib(Path::new(&path)))
            .expect("load fixture");
        runner.bind_core(Arc::new(Ctx { generation: 1 }));
        let tools: Vec<String> = runner.bound_tools().into_iter().map(|(n, _)| n).collect();
        assert!(
            tools.iter().any(|n| n == "fixture_echo"),
            "fixture tool bound: {tools:?}"
        );
        let out = rt.block_on(runner.emit(ExtensionEvent::TurnStart {
            turn_id: "t1".into(),
        }));
        match out.event {
            ExtensionEvent::TurnStart { turn_id } => {
                assert_eq!(
                    turn_id, "fixture:t1",
                    "fixture handler dispatched (transform proof)"
                );
            }
            other => panic!("expected TurnStart, got {other:?}"),
        }
    }
}
