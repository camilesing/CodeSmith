//! Workspace trust + config-path resolution helpers.
//!
//! These functions resolve the CodeSmith config file (`~/.codesmith/config.toml`
//! or `$CODESMITH_CONFIG_PATH`) and determine whether a given workspace is
//! marked trusted in it. They were moved here from the TUI's `config.rs` so
//! that terminal-agnostic modules (`project_context`) can perform trust
//! checks without depending on the host. The CLI re-exports them at the
//! historical `crate::config::` paths for backwards compatibility.

/// `$HOME`, or `$USERPROFILE` on Windows, as an owned path when set and
/// non-empty.
fn effective_home_dir() -> Option<std::path::PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(path) = std::env::var_os(key)
            && !path.is_empty()
        {
            return Some(std::path::PathBuf::from(path));
        }
    }
    None
}

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Canonicalize a path, falling back to a lexically absolutized copy on
/// failure (e.g. the path does not exist yet). Keeps comparisons stable
/// across symlink/realpath differences and — unlike a raw-path fallback —
/// produces the same key whether or not the target currently exists on disk.
pub fn canonicalize_or_keep(path: &Path) -> PathBuf {
    path.canonicalize()
        .unwrap_or_else(|_| lexical_absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// `std::path::absolute` + lexical `.`/`..` normalization, so trust keys are
/// stable regardless of filesystem state.
fn lexical_absolute(path: &Path) -> std::io::Result<PathBuf> {
    let abs = std::path::absolute(path)?;
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// Expand a leading `~` (tilde expansion via `shellexpand`) to an absolute
/// path. Only the tilde form is expanded — no env-var substitution happens.
pub fn expand_path(path: &str) -> PathBuf {
    // `~` is the home shorthand only when followed by a path separator (or
    // nothing). Backslash counts as a separator on Windows only: on Unix it
    // is a legal filename character, so `~\foo` must stay a relative path
    // instead of silently resolving to `$HOME/foo` and missing trust keys.
    #[cfg(windows)]
    let is_tilde_sep = |s: &str| s.is_empty() || s.starts_with('/') || s.starts_with('\\');
    #[cfg(not(windows))]
    let is_tilde_sep = |s: &str| s.is_empty() || s.starts_with('/');
    if let Some(stripped) = path.strip_prefix('~')
        && is_tilde_sep(stripped)
        && let Some(mut home) = effective_home_dir()
    {
        #[cfg(windows)]
        let suffix = stripped.trim_start_matches(['/', '\\']);
        #[cfg(not(windows))]
        let suffix = stripped.trim_start_matches('/');
        if !suffix.is_empty() {
            home.push(suffix);
        }
        return home;
    }

    let expanded = shellexpand::tilde(path);
    PathBuf::from(expanded.as_ref())
}

/// `expand_path` for an owned `PathBuf`.
pub fn expand_pathbuf(path: PathBuf) -> PathBuf {
    if let Some(raw) = path.to_str() {
        return expand_path(raw);
    }
    path
}

/// Resolve the active config file path: `$CODESMITH_CONFIG_PATH` first, then
/// the home-directory default.
pub fn default_config_path() -> Option<PathBuf> {
    env_config_path().or_else(home_config_path)
}

/// Home-directory config path (`~/.codesmith/config.toml`), honoring the
/// documented `CODESMITH_HOME` base-directory override (CONFIGURATION.md:
/// "override the base data directory"). Delegating to
/// `codesmith_config::default_config_path` keeps the engine's config load,
/// the workspace-trust store (`is_workspace_trusted` /
/// `save_workspace_trust`), and the `codesmith config` facade resolving the
/// same file instead of splitting between `$CODESMITH_HOME` and `$HOME`.
pub fn home_config_path() -> Option<PathBuf> {
    codesmith_config::default_config_path().ok()
}

/// Config path overridden via the `CODESMITH_CONFIG_PATH` environment variable.
pub fn env_config_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("CODESMITH_CONFIG_PATH") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return Some(expand_path(trimmed));
        }
    }
    None
}

/// Canonicalized string key under which a workspace is filed in the config.
pub fn workspace_config_key(workspace: &Path) -> String {
    canonicalize_or_keep(workspace)
        .to_string_lossy()
        .into_owned()
}

/// The `config.toml` table holding per-workspace trust entries
/// (`[projects."<path>"] trust_level = "trusted"`). Read and written as raw
/// TOML here, outside both config models — the unknown-key check counts it
/// as known through this constant.
pub const PROJECTS_TABLE: &str = "projects";

/// Whether a trust-level string equals "trusted" (case-insensitive).
pub fn is_trusted_level(level: &str) -> bool {
    level.trim().eq_ignore_ascii_case("trusted")
}

/// Look up the `trust_level` for `workspace` in a parsed config document.
pub fn workspace_trust_level_from_doc<'a>(
    doc: &'a toml::Value,
    workspace: &Path,
) -> Option<&'a str> {
    let workspace = canonicalize_or_keep(workspace);
    let projects = doc.get(PROJECTS_TABLE)?.as_table()?;
    for (raw_path, project) in projects {
        let project_path = canonicalize_or_keep(&expand_path(raw_path));
        if project_path == workspace {
            return project.get("trust_level").and_then(toml::Value::as_str);
        }
    }
    None
}

/// Whether `workspace` is marked trusted in the CodeSmith config file.
///
/// Fail-closed: an unreadable or unparseable config leaves the workspace
/// untrusted. Read failures other than "file missing" and parse failures
/// are logged (`tracing::warn!`) so a corrupted or permission-denied config
/// is distinguishable from a genuinely untrusted workspace instead of
/// silently re-prompting users who already ran the trust wizard.
pub fn is_workspace_trusted(workspace: &Path) -> bool {
    let Some(config_path) = default_config_path() else {
        return false;
    };
    let raw = match fs::read_to_string(&config_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(err) => {
            tracing::warn!(
                path = %config_path.display(),
                error = %err,
                "failed to read CodeSmith config; treating workspace as untrusted"
            );
            return false;
        }
    };
    let doc = match toml::from_str::<toml::Value>(&raw) {
        Ok(doc) => doc,
        Err(err) => {
            tracing::warn!(
                path = %config_path.display(),
                error = %err,
                "failed to parse CodeSmith config; treating workspace as untrusted"
            );
            return false;
        }
    };
    workspace_trust_level_from_doc(&doc, workspace).is_some_and(is_trusted_level)
}

/// Write `trust_level = "trusted"` for `workspace` into a parsed config
/// document. The pure half of [`save_workspace_trust`], so callers already
/// editing the config file (the CLI first-run wizard) can batch the trust
/// write into their own single write.
pub fn apply_workspace_trust(doc: &mut toml::Value, workspace: &Path) -> Result<()> {
    let root = doc
        .as_table_mut()
        .context("Config root must be a TOML table.")?;
    let projects = root
        .entry(PROJECTS_TABLE.to_string())
        .or_insert_with(|| toml::Value::Table(toml::value::Table::new()))
        .as_table_mut()
        .context("`projects` must be a table.")?;
    let project = projects
        .entry(workspace_config_key(workspace))
        .or_insert_with(|| toml::Value::Table(toml::value::Table::new()))
        .as_table_mut()
        .context("Project entry must be a table.")?;
    project.insert(
        "trust_level".to_string(),
        toml::Value::String("trusted".to_string()),
    );
    Ok(())
}

/// Persist workspace trust into the CodeSmith config file via a raw TOML
/// merge that preserves every unrelated field. Moved from the TUI's
/// `config.rs` (same behavior byte-for-byte) so the CLI first-run wizard
/// performs the identical write; the CLI re-exports this path.
///
/// The read-modify-write runs under the crate's shared fd-lock helper
/// (sibling `config.toml.lock`) — the same lock `with_settings_lock`
/// gives every other config.toml writer (`/network` edits, the wizard's
/// batched persist, `persist_root_string_key`), so any two of them
/// serialize instead of merging from stale snapshots. The write itself
/// goes through `write_config_file_private`, a temp-file + rename, so
/// concurrent readers never observe a torn TOML file.
pub fn save_workspace_trust(workspace: &Path) -> Result<PathBuf> {
    let config_path = default_config_path()
        .context("Failed to resolve config path: home directory not found.")?;
    ensure_parent_dir_private(&config_path)?;

    crate::settings_file::with_settings_lock(&config_path, || {
        // Edited in place through `toml_edit`, so the file's comments,
        // formatting and unknown keys survive the write. A `toml::Value`
        // round-trip used to rewrite the whole file as boilerplate — the
        // same loss `config set` had (IT round 1, BUG-CFG-02).
        let mut doc: toml_edit::DocumentMut = if config_path.exists() {
            fs::read_to_string(&config_path)?
                .parse()
                .with_context(|| format!("Failed to parse config at {}", config_path.display()))?
        } else {
            toml_edit::DocumentMut::new()
        };
        {
            let key = workspace_config_key(workspace);
            let projects = doc
                .as_table_mut()
                .entry("projects")
                .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
                .as_table_mut()
                .context("`projects` must be a table.")?;
            let project = projects
                .entry(key.as_str())
                .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
                .as_table_mut()
                .context("Project entry must be a table.")?;
            project.insert(
                "trust_level",
                toml_edit::Item::from(toml_edit::Value::from("trusted")),
            );
        }
        codesmith_config::write_config_file_private(&config_path, &doc.to_string())
            .with_context(|| format!("Failed to write config to {}", config_path.display()))?;
        // The `&config_path` lock argument still borrows it, so hand back
        // a clone instead of moving it out of the closure.
        Ok(config_path.clone())
    })
}

/// `create_dir_all` on the parent plus a best-effort Unix tightening of
/// group/other bits. `create_dir_all` can create several intermediate
/// components, so the tightening walks every component this call actually
/// created (pre-existing ancestors further up are out of scope to modify);
/// otherwise a custom `CODESMITH_CONFIG_PATH` like
/// `~/creds/nested/.codesmith/config.toml` would leave the fresh `~/creds`
/// and `~/creds/nested` at umask defaults. Mirrors the CLI's
/// `ensure_parent_dir`: filesystems that reject chmod (Docker bind-mounts
/// of NTFS, network shares — #897) only get a warning; the directory
/// already exists by then, so the write continues.
fn ensure_parent_dir_private(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        // Deepest ancestor that already exists before the create below.
        let mut deepest_existing = parent.to_path_buf();
        while !deepest_existing.exists() {
            match deepest_existing.parent() {
                Some(p) if !p.as_os_str().is_empty() => deepest_existing = p.to_path_buf(),
                _ => break,
            }
        }
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
        #[cfg(unix)]
        {
            let mut dir = parent.to_path_buf();
            loop {
                // Break BEFORE tightening the boundary: `deepest_existing`
                // existed before this call, and the documented contract is
                // that pre-existing ancestors further up are out of scope.
                // Tightening it too chmod'ed `$HOME` (first run, no
                // `~/.codesmith`) or even `/` (fully-missing
                // `CODESMITH_CONFIG_PATH` chain, root containers).
                if dir == deepest_existing {
                    break;
                }
                tighten_dir_mode_best_effort(&dir);
                match dir.parent() {
                    Some(p) if !p.as_os_str().is_empty() => dir = p.to_path_buf(),
                    _ => break,
                }
            }
        }
    }
    Ok(())
}

/// Best-effort `& !0o077` tightening of group/other bits with the
/// warn-and-continue semantics documented on [`ensure_parent_dir_private`].
#[cfg(unix)]
fn tighten_dir_mode_best_effort(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(dir) {
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            let mut perms = meta.permissions();
            perms.set_mode(mode & !0o077);
            if let Err(err) = fs::set_permissions(dir, perms) {
                tracing::warn!(
                    path = %dir.display(),
                    error = %err,
                    "could not tighten parent dir permissions; \
                     filesystem may not support Unix chmod. Continuing."
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::home_config_path;
    // Only the non-Windows test below expands a path.
    #[cfg(not(windows))]
    use super::expand_path;

    /// IT round 1 (CFG-02's sibling): the trust write round-tripped the
    /// file through `toml::Value` and rewrote it as boilerplate. It edits
    /// in place now — comments, unknown keys and the file's own formatting
    /// survive, and the marker lands under `[projects."<ws>"]`.
    #[test]
    fn save_workspace_trust_keeps_comments_and_extras() {
        let _env = crate::test_support::lock_test_env();
        let scratch = tempfile::tempdir().expect("scratch CODESMITH_HOME");
        let _guard =
            crate::test_support::EnvVarGuard::set("CODESMITH_HOME", scratch.path().as_os_str());
        let config = home_config_path().expect("home config path");
        std::fs::create_dir_all(config.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &config,
            "# keep me\nprovider = \"deepseek\" # trailing\n\n[extra]\nx = 1\n",
        )
        .expect("fixture");
        let workspace = scratch.path().join("ws");

        let saved = super::save_workspace_trust(&workspace).expect("save");
        assert_eq!(saved, config);
        let text = std::fs::read_to_string(&config).expect("read back");
        assert!(text.starts_with("# keep me\n"), "{text}");
        assert!(
            text.contains("provider = \"deepseek\" # trailing"),
            "{text}"
        );
        assert!(text.contains("[extra]\nx = 1"), "{text}");
        assert!(text.contains("trust_level = \"trusted\""), "{text}");
        assert!(super::is_workspace_trusted(&workspace));
    }

    #[cfg(not(windows))]
    #[test]
    fn backslash_after_tilde_is_not_a_home_separator_on_unix() {
        // Backslash is a legal filename character on Unix: `~\foo` is a
        // relative path, not `$HOME/foo`, and must survive expansion
        // untouched so trust-key comparisons don't silently miss.
        assert_eq!(expand_path(r"~\foo").to_str(), Some(r"~\foo"));
    }

    #[test]
    fn home_config_path_honors_codesmith_home_override() {
        let _env = crate::test_support::lock_test_env();
        let scratch = tempfile::tempdir().expect("scratch CODESMITH_HOME");
        let _guard =
            crate::test_support::EnvVarGuard::set("CODESMITH_HOME", scratch.path().as_os_str());

        assert_eq!(
            home_config_path(),
            Some(scratch.path().join("config.toml")),
            "CODESMITH_HOME is the documented base-data-directory override \
             (CONFIGURATION.md); the config file must resolve under it"
        );
    }
}
