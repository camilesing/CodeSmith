//! `codesmith update-inner` — the inner phase of `update`.
//!
//! `codes update` replaces the binary and then runs this command on the new
//! one: a single, idempotent pass over `~/.codesmith/` that brings every
//! persisted record up to the running build — the old binary cannot know the
//! new schema. Safe to run by hand at any time: each step either does its
//! work or reports that nothing was needed, and nothing is deleted.
//!
//! Steps, in order:
//!
//! 1. **Legacy state files** — a `state.db` / `events.jsonl` an earlier
//!    app-server left next to `--config`, or a hook log under
//!    `<launch dir>/.codesmith/`, moves under the home when its place there
//!    is free (`codesmith_app_server::adopt_legacy_state_files`). First,
//!    because opening the database would create the very file that blocks
//!    the move.
//! 2. **Legacy nested home** — the v0.10–v0.12 state under
//!    `<home>/.codesmith/` moves up (`task_manager::migrate_nested_home`).
//! 3. **State schema** — open `state.db`; `StateStore::open` applies the
//!    pending `user_version` steps.
//! 4. **Database permissions** — `state.db`, `index/<ws-hash>/index.db` and
//!    `index/<ws-hash>/sessions.db`, each with its `-wal` / `-shm` sidecar,
//!    become owner-only (0600 on Unix) when an earlier build left them at
//!    the umask's default (`step_database_permissions`).
//! 5. **Session catalog** — rebuild state.db's `session_catalog` from the
//!    saved-session files when it no longer mirrors them
//!    (`crate::session_catalog`).
//!
//! Steps 1 and 2 keep their lazy twins — the app-server's start and the
//! CLI's own process start (before any subcommand dispatches) run the same
//! functions — for installs that never pass through `codes update` (npm, the
//! desktop bundle). Through the CLI, step 2 therefore usually reports
//! already current: the start-up twin ran moments earlier.
//!
//! What it does not do: it does not touch config files, saved sessions,
//! journals, or anything a user authors, and it runs no network. A step that
//! fails is reported and the pass continues; the command exits non-zero so
//! `update` can point back at it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use codesmith_session::store::FileSessionStore;
use codesmith_state::StateStore;

/// Run the migration pass over the CodeSmith home (`$CODESMITH_HOME`,
/// default `~/.codesmith/`). Blocking work, so the body runs under
/// `spawn_blocking`.
pub(crate) async fn run(config: Option<PathBuf>) -> Result<()> {
    let home = codesmith_config::codesmith_home()?;
    tokio::task::spawn_blocking(move || migrate(&home, config.as_deref()))
        .await
        .context("update-inner worker panicked")?
}

/// Blocking body, over an explicit home — what the tests drive. Prints one
/// line per step; a failing step does not stop the pass, but fails the run.
pub(crate) fn migrate(home: &Path, config: Option<&Path>) -> Result<()> {
    println!("Migrating {} (update-inner)", home.display());
    let steps: [(&str, Outcome); 5] = [
        ("legacy state files", step_legacy_state_files(home, config)),
        ("legacy nested home", step_legacy_nested_home(home)),
        ("state schema", step_state_schema(home)),
        ("database permissions", step_database_permissions(home)),
        ("session catalog", step_session_catalog(home)),
    ];
    let mut failed = 0usize;
    for (name, outcome) in steps {
        match outcome {
            Outcome::Done(detail) => println!("  ✓ {name}: {detail}"),
            Outcome::AlreadyCurrent => println!("  · {name}: already current"),
            Outcome::Failed(err) => {
                failed += 1;
                eprintln!("  ✗ {name}: {err:#}");
            }
        }
    }
    if failed > 0 {
        bail!(
            "{failed} update-inner step(s) failed; fix the cause and run `codesmith update-inner` again"
        );
    }
    Ok(())
}

/// One step's result, as the report prints it.
enum Outcome {
    Done(String),
    AlreadyCurrent,
    Failed(anyhow::Error),
}

fn step_legacy_state_files(home: &Path, config: Option<&Path>) -> Outcome {
    let launch_dir = std::env::current_dir().ok();
    let moved = codesmith_app_server::adopt_legacy_state_files(home, config, launch_dir.as_deref());
    if moved.is_empty() {
        Outcome::AlreadyCurrent
    } else {
        Outcome::Done(format!(
            "moved {}",
            moved
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

fn step_legacy_nested_home(home: &Path) -> Outcome {
    if crate::task_manager::migrate_nested_home(home) {
        Outcome::Done(format!(
            "merged {} into the home",
            home.join(codesmith_config::CODESMITH_APP_DIR).display()
        ))
    } else {
        Outcome::AlreadyCurrent
    }
}

fn step_state_schema(home: &Path) -> Outcome {
    match StateStore::open(Some(home.join("state.db"))).and_then(|state| state.user_version()) {
        Ok(version) => Outcome::Done(format!("state.db at schema v{version}")),
        Err(err) => Outcome::Failed(err),
    }
}

/// Bring every SQLite database file under `home` to owner-only: the
/// state database, each workspace's symbol and session index, and their
/// `-wal` / `-shm` sidecars. Files this build creates start 0600; the step
/// catches the ones an earlier build left at the umask's default. A file
/// already 0600 is not touched, so the pass reports already current the
/// next time. A chmod the filesystem refuses fails the step, like any
/// other.
fn step_database_permissions(home: &Path) -> Outcome {
    match tighten_database_permissions(home) {
        Ok(tightened) if tightened.is_empty() => Outcome::AlreadyCurrent,
        Ok(tightened) => Outcome::Done(format!(
            "{} file(s) set to 0600: {}",
            tightened.len(),
            tightened
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Err(err) => Outcome::Failed(err),
    }
}

/// Every existing database file under `home` — `state.db`, each
/// `index/<ws-hash>/index.db` and `sessions.db`, and their `-wal` /
/// `-shm` sidecars — set to owner-only; returns the ones that changed.
fn tighten_database_permissions(home: &Path) -> Result<Vec<PathBuf>> {
    let mut databases = vec![home.join("state.db")];
    if let Ok(workspaces) = std::fs::read_dir(home.join("index")) {
        for workspace in workspaces.flatten() {
            for name in ["index.db", "sessions.db"] {
                databases.push(workspace.path().join(name));
            }
        }
    }
    let mut tightened = Vec::new();
    for database in databases {
        for path in [
            database.clone(),
            with_suffix(&database, "-wal"),
            with_suffix(&database, "-shm"),
        ] {
            tighten_to_owner_only(&path, &mut tightened)?;
        }
    }
    Ok(tightened)
}

/// `path` with `suffix` appended to its file name (`state.db` →
/// `state.db-wal`).
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut suffixed = path.as_os_str().to_os_string();
    suffixed.push(suffix);
    PathBuf::from(suffixed)
}

/// Set an existing `path` to 0600 unless it already is; record it under
/// `tightened` when it changed. A missing path is nothing to do.
#[cfg(unix)]
fn tighten_to_owner_only(path: &Path, tightened: &mut Vec<PathBuf>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(());
    };
    if meta.permissions().mode() & 0o777 == 0o600 {
        return Ok(());
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting {} to 0600", path.display()))?;
    tightened.push(path.to_path_buf());
    Ok(())
}

/// Nothing to tighten: the mode is a Unix concept.
#[cfg(not(unix))]
fn tighten_to_owner_only(_path: &Path, _tightened: &mut Vec<PathBuf>) -> Result<()> {
    Ok(())
}

fn step_session_catalog(home: &Path) -> Outcome {
    let run = || -> Result<Option<String>> {
        let sessions_dir = home.join("sessions");
        if !sessions_dir.exists() {
            return Ok(None);
        }
        let store = FileSessionStore::new(sessions_dir).context("opening the session store")?;
        let state = StateStore::open(Some(home.join("state.db")))?;
        if crate::session_catalog::is_fresh(&store, &state)? {
            return Ok(None);
        }
        let indexed = crate::session_catalog::rebuild(&store, &state)?;
        Ok(Some(format!("{} sessions indexed", indexed.len())))
    };
    match run() {
        Ok(Some(detail)) => Outcome::Done(detail),
        Ok(None) => Outcome::AlreadyCurrent,
        Err(err) => Outcome::Failed(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codesmith_session::store::SavedSession;
    use codesmith_state::SCHEMA_VERSION;

    fn saved(id: &str) -> SavedSession {
        serde_json::from_value(serde_json::json!({
            "metadata": {
                "id": id,
                "title": id,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
                "message_count": 0,
                "total_tokens": 0,
                "model": "m",
                "workspace": "/ws",
            },
            "messages": [],
            "system_prompt": null,
        }))
        .expect("saved session")
    }

    #[test]
    fn migrate_adopts_legacy_state_first_then_indexes_sessions_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        // A legacy layout: the database and hook log next to a config file
        // outside the home, v0.10–v0.12 state nested one level too deep,
        // and a saved session nothing has cataloged yet.
        let legacy_dir = tmp.path().join("legacy");
        let config = legacy_dir.join("config.toml");
        std::fs::create_dir_all(&legacy_dir).expect("legacy dir");
        std::fs::write(&config, "").expect("config");
        drop(StateStore::open(Some(legacy_dir.join("state.db"))).expect("legacy db"));
        // An earlier build's database: created through the umask, 0644.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                legacy_dir.join("state.db"),
                std::fs::Permissions::from_mode(0o644),
            )
            .expect("chmod");
        }
        std::fs::write(legacy_dir.join("events.jsonl"), "{}\n").expect("log");
        let nested_tasks = home.join(".codesmith").join("tasks");
        std::fs::create_dir_all(&nested_tasks).expect("nested tasks");
        std::fs::write(nested_tasks.join("t.json"), "{}").expect("task");
        FileSessionStore::new(home.join("sessions"))
            .expect("store")
            .save_session(&saved("s1"))
            .expect("save");

        migrate(&home, Some(&config)).expect("first pass");

        // The legacy database reached the home before anything opened it —
        // a state.db created first would have blocked the move — and the
        // hook log, the nested tasks directory came along.
        assert!(!legacy_dir.join("state.db").exists());
        assert!(home.join("events.jsonl").is_file());
        assert!(home.join("tasks").join("t.json").is_file());
        assert!(!home.join(".codesmith").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(home.join("state.db"))
                .expect("stat")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o600,
                "the adopted database is tightened in the same pass"
            );
        }
        // The adopted database carries the running schema and the catalog.
        let state = StateStore::open(Some(home.join("state.db"))).expect("state");
        assert_eq!(state.user_version().expect("version"), SCHEMA_VERSION);
        assert_eq!(
            state
                .session_catalog()
                .expect("catalog")
                .expect("written")
                .len(),
            1
        );

        // Everything is current on the second pass.
        assert!(matches!(
            step_legacy_state_files(&home, Some(&config)),
            Outcome::AlreadyCurrent
        ));
        assert!(matches!(
            step_legacy_nested_home(&home),
            Outcome::AlreadyCurrent
        ));
        assert!(matches!(
            step_session_catalog(&home),
            Outcome::AlreadyCurrent
        ));
        assert!(matches!(
            step_database_permissions(&home),
            Outcome::AlreadyCurrent
        ));
        migrate(&home, Some(&config)).expect("second pass");
    }

    /// Databases an earlier build left at the umask's default — the state
    /// database, a workspace's two indexes, WAL sidecars included — become
    /// owner-only in one pass, and the next pass has nothing to do.
    #[cfg(unix)]
    #[test]
    fn database_permissions_step_tightens_existing_files_once() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let index = home.join("index").join("0123456789abcdef");
        std::fs::create_dir_all(&index).expect("index dir");
        let planted = [
            home.join("state.db"),
            home.join("state.db-wal"),
            home.join("state.db-shm"),
            index.join("index.db"),
            index.join("sessions.db"),
            index.join("sessions.db-wal"),
        ];
        for path in &planted {
            std::fs::write(path, []).expect("plant");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        }
        let mode =
            |path: &Path| std::fs::metadata(path).expect("stat").permissions().mode() & 0o777;

        match step_database_permissions(&home) {
            Outcome::Done(detail) => {
                assert!(detail.starts_with("6 file(s) set to 0600: "), "{detail}")
            }
            Outcome::AlreadyCurrent => panic!("0644 files must be tightened"),
            Outcome::Failed(err) => panic!("tightening failed: {err:#}"),
        }
        for path in &planted {
            assert_eq!(mode(path), 0o600, "{}", path.display());
        }
        assert!(matches!(
            step_database_permissions(&home),
            Outcome::AlreadyCurrent
        ));
    }
}
