//! Saved-session listings through the state catalog (state.db v4).
//!
//! Predecessor this replaces on the listing surfaces: the per-file parse in
//! `FileSessionStore::list_sessions` — a 64 KB prefix read and a string
//! scrape of the `metadata` block per snapshot, a full read as the fallback —
//! run on every `sessions list`, `/sessions`, ACP `session/list` and resume
//! picker. The files stay authoritative: this module only decides whether the
//! catalog still mirrors them, by (mtime, size) per snapshot (one `stat`
//! each, no reads), and rebuilds it from the store when it does not.
//! `codesmith update-inner` runs the same rebuild ahead of time.
//!
//! Degrades to the store scan whenever the catalog cannot be read or
//! written: a derived index never fails a listing.
//!
//! Known limitations:
//! - an unparseable snapshot is on disk but never in the catalog, so a store
//!   carrying one rescans on every listing (what the scan path did anyway);
//! - a snapshot renamed by hand (file stem no longer its session id) never
//!   matches a row, with the same effect;
//! - the catalog reflects the snapshot file only — a transcript a journal
//!   grew past its snapshot is listed by the snapshot's metadata, exactly as
//!   the scan path lists it.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use codesmith_session::store::{FileSessionStore, SessionMetadata};
use codesmith_state::{SessionCatalogEntry, SessionCatalogStamp, StateStore};

/// The saved sessions, newest first: the catalog at the default state
/// location when it mirrors the files, a rebuilt one otherwise, the store
/// scan whenever the catalog cannot serve (see the module docs).
pub(crate) fn list_sessions(store: &FileSessionStore) -> io::Result<Vec<SessionMetadata>> {
    let state = match StateStore::open(None) {
        Ok(state) => state,
        Err(err) => {
            tracing::debug!(%err, "session catalog unavailable; listing from the store");
            return store.list_sessions();
        }
    };
    list_sessions_with(store, &state)
}

/// [`list_sessions`] over an explicit state store.
pub(crate) fn list_sessions_with(
    store: &FileSessionStore,
    state: &StateStore,
) -> io::Result<Vec<SessionMetadata>> {
    match serve_from_catalog(store, state) {
        Ok(sessions) => Ok(sessions),
        Err(err) => {
            tracing::debug!(%err, "session catalog could not serve; listing from the store");
            store.list_sessions()
        }
    }
}

/// The catalog's answer when it can give one: its rows when fresh, a rebuild
/// when not. A fresh catalog with no rows is the empty store's mirror (no
/// rows reads as never written), so the answer is empty rather than a scan.
fn serve_from_catalog(
    store: &FileSessionStore,
    state: &StateStore,
) -> Result<Vec<SessionMetadata>> {
    if is_fresh(store, state)? {
        match state.session_catalog()? {
            Some(entries) => decode(entries),
            None => Ok(Vec::new()),
        }
    } else {
        rebuild(store, state)
    }
}

/// Whether the catalog mirrors the store's snapshot files right now.
pub(crate) fn is_fresh(store: &FileSessionStore, state: &StateStore) -> Result<bool> {
    let on_disk = snapshot_stamps(store.sessions_dir())?;
    Ok(state.session_catalog_is_fresh(&on_disk)?)
}

/// Rebuild the catalog from the store — every parseable snapshot becomes a
/// row stamped with its file's (mtime, size) — and return the sessions
/// indexed, newest first.
///
/// The stamps are taken before the scan, not after it. A snapshot rewritten
/// between the two reads would otherwise be cataloged with its new
/// generation over the metadata read before the write, and the next
/// freshness check would call that row fresh — it would serve the old
/// metadata until the file changed again. Stamped first, a rewrite in that
/// window leaves the row's generation behind the file's, and the next check
/// rebuilds.
pub(crate) fn rebuild(
    store: &FileSessionStore,
    state: &StateStore,
) -> Result<Vec<SessionMetadata>> {
    let stamps = snapshot_stamps(store.sessions_dir())?;
    let sessions = store.list_sessions().context("listing saved sessions")?;
    let stamp_of: HashMap<&str, &SessionCatalogStamp> = stamps
        .iter()
        .map(|stamp| (stamp.session_id.as_str(), stamp))
        .collect();
    let indexed_at = chrono::Utc::now().timestamp();
    // A session the scan read but the directory no longer lists is cataloged
    // without a generation: the next freshness check rebuilds.
    let unstamped = SessionCatalogStamp {
        session_id: String::new(),
        snapshot_mtime_ms: 0,
        snapshot_size: 0,
    };
    let entries: Vec<SessionCatalogEntry> = sessions
        .iter()
        .map(|meta| {
            entry_from(
                meta,
                stamp_of
                    .get(meta.id.as_str())
                    .copied()
                    .unwrap_or(&unstamped),
            )
        })
        .collect();
    state.replace_session_catalog(&entries, indexed_at)?;
    Ok(sessions)
}

/// The catalog's rows as sessions, newest first. A row whose metadata no
/// longer decodes fails the read, so the caller falls back to the scan rather
/// than drop a session from a listing.
fn decode(entries: Vec<SessionCatalogEntry>) -> Result<Vec<SessionMetadata>> {
    let mut sessions: Vec<SessionMetadata> = Vec::with_capacity(entries.len());
    for entry in &entries {
        sessions.push(
            serde_json::from_str(&entry.metadata_json)
                .with_context(|| format!("decoding cataloged session {}", entry.session_id))?,
        );
    }
    sessions.sort_by_key(|meta| std::cmp::Reverse(meta.updated_at));
    Ok(sessions)
}

fn entry_from(meta: &SessionMetadata, stamp: &SessionCatalogStamp) -> SessionCatalogEntry {
    SessionCatalogEntry {
        session_id: meta.id.clone(),
        workspace: meta.workspace.display().to_string(),
        archived: meta.archived,
        created_at: meta.created_at.timestamp(),
        updated_at: meta.updated_at.timestamp(),
        title: meta.title.clone(),
        model: meta.model.clone(),
        message_count: meta.message_count as i64,
        snapshot_mtime_ms: stamp.snapshot_mtime_ms,
        snapshot_size: stamp.snapshot_size,
        // A metadata block that cannot serialize catalogs as the empty
        // string, which fails `decode` and sends that listing to the scan.
        metadata_json: serde_json::to_string(meta).unwrap_or_default(),
    }
}

/// Every snapshot file under `sessions_dir` (`.json`, regular file) with its
/// (mtime, size); a missing directory is an empty store.
fn snapshot_stamps(sessions_dir: &Path) -> Result<Vec<SessionCatalogStamp>> {
    let entries = match std::fs::read_dir(sessions_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("listing {}", sessions_dir.display()));
        }
    };
    let mut stamps = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("listing {}", sessions_dir.display()))?;
        let path = entry.path();
        // `<id>.json` only: journals are `.jsonl`, artifacts live in subdirectories.
        if !path.extension().is_some_and(|ext| ext == "json") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        stamps.push(SessionCatalogStamp {
            session_id: id.to_string(),
            snapshot_mtime_ms: meta
                .modified()
                .ok()
                .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_millis() as i64),
            snapshot_size: meta.len() as i64,
        });
    }
    Ok(stamps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use codesmith_session::store::SavedSession;
    use std::time::Duration;

    fn saved(id: &str, title: &str, updated_minute: u32) -> SavedSession {
        serde_json::from_value(serde_json::json!({
            "metadata": {
                "id": id,
                "title": title,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": format!("2026-01-01T00:{updated_minute:02}:00Z"),
                "message_count": 2,
                "total_tokens": 12,
                "model": "m",
                "workspace": "/ws",
            },
            "messages": [],
            "system_prompt": null,
        }))
        .expect("saved session")
    }

    fn ids(sessions: &[SessionMetadata]) -> Vec<&str> {
        sessions.iter().map(|meta| meta.id.as_str()).collect()
    }

    #[test]
    fn listings_come_from_the_catalog_until_a_snapshot_changes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let store = FileSessionStore::new(home.join("sessions")).expect("store");
        let state = StateStore::open(Some(home.join("state.db"))).expect("state");
        assert!(state.session_catalog().expect("catalog").is_none());

        // First listing: nothing cataloged, so the store is scanned and
        // mirrored; the result is what the scan produced, newest first.
        store.save_session(&saved("s1", "one", 1)).expect("save");
        store.save_session(&saved("s2", "two", 2)).expect("save");
        let listed = list_sessions_with(&store, &state).expect("list");
        assert_eq!(ids(&listed), ["s2", "s1"]);
        assert_eq!(
            state
                .session_catalog()
                .expect("catalog")
                .expect("written")
                .len(),
            2
        );
        assert!(is_fresh(&store, &state).expect("fresh"));

        // A rewritten snapshot and a file the catalog never saw (saves that
        // bypassed the listing) each make the next listing rebuild.
        std::thread::sleep(Duration::from_millis(5));
        store
            .save_session(&saved("s1", "one, retitled", 3))
            .expect("resave");
        store.save_session(&saved("s3", "three", 4)).expect("save");
        assert!(!is_fresh(&store, &state).expect("stale"));
        let listed = list_sessions_with(&store, &state).expect("list");
        assert_eq!(ids(&listed), ["s3", "s1", "s2"]);
        assert!(listed[1].title.contains("retitled"));
        assert!(is_fresh(&store, &state).expect("fresh"));

        // A file deleted behind the catalog's back drops its row on the
        // next listing — the scan path's behaviour, without the parse.
        std::fs::remove_file(home.join("sessions").join("s2.json")).expect("remove");
        let listed = list_sessions_with(&store, &state).expect("list");
        assert_eq!(ids(&listed), ["s3", "s1"]);
    }
}
