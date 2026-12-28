//! Session-level state, derived once for every reader of a thread's event
//! tail: the `running` flag, the list row's stamp, and the last turn's error.
//!
//! Replaces `sessions::relay_turn_lifecycle` and the follow loop's two direct
//! `push_control_projection` calls at `turn.started` / `turn.completed` — the
//! facts those derived separately on the follow loop and on the background
//! waterfall watcher, under three replay semantics between them. Both readers
//! now hand every envelope to [`ingest`], the one place that folds a turn
//! boundary into the session's state and announces it on `$events`; an
//! envelope whose thread `seq` the session already took is dropped there, so
//! a followed session's second reader emits nothing. A `$events` sink that
//! opens after the fact is brought up to date by [`replay_frames`]. Reads
//! that already carry the same facts (the list, the control baseline, the
//! follow snapshot) seed the state without a second runtime request.
//!
//! What it does not do: the state is bridge-process memory — a restart
//! re-seeds it from the first list/detail reads, and an error the previous
//! process relayed is forgotten unless its session is among the control
//! baseline's reads. A turn that ends while no reader is attached stays
//! `running` until a later read corrects it. A session the bridge never listed
//! has no state here. The control projection's content is still
//! `sessions::projection_values`; this module only remembers what was last
//! pushed.

use std::collections::HashMap;
use std::time::Instant;

use serde_json::{Value, json};

use super::mapper::{epoch_ms, turn_end_reason, turn_error_text};
use super::{HostState, sessions};

/// One session's derived facts, absent until the bridge reads or observes
/// the session.
#[derive(Debug, Default)]
pub struct SessionState {
    /// The `running` flag, once a lifecycle envelope or a seeded read set it.
    pub running: Option<bool>,
    /// The list row's stamp (epoch ms) of the last settled turn; moves only
    /// forward.
    pub updated_at_ms: Option<i64>,
    /// The last turn's failure text, while that turn stopped on an error and
    /// no newer turn started.
    pub last_error: Option<String>,
    /// The projection values last recorded for the session (see
    /// [`record_projection`]).
    pub last_projection: Option<Value>,
    /// The thread `seq` of the last lifecycle envelope ingested: a reader
    /// delivering an envelope at or below it is a duplicate.
    last_seq: Option<u64>,
    /// When the last fold's facts were established: an ingested envelope's
    /// arrival, or the moment its read began for a seed. A fold that began
    /// before it carries older facts and changes nothing (see [`seed`] and
    /// [`seed_summaries`]).
    folded_at: Option<Instant>,
    /// Whether a lifecycle envelope (not a seeded read) set the facts. The
    /// `$events` replay announces `running` only for a session the bridge
    /// itself saw run: the client reads a `running: false` arriving before
    /// its list baseline as a stop it has not seen yet (the sidebar's
    /// completion mark), which a session that merely sits in the list is not.
    observed: bool,
}

/// The one rule for a runtime turn status that keeps a session running
/// (`turn.completed` covers every terminal status — a stop, an interrupt, a
/// cancel). The list row, the open-turn lookup and the seeds all read it.
pub fn is_running_status(status: &str) -> bool {
    matches!(status, "in_progress" | "queued")
}

/// One `api-session/status` emit frame for the gateway's `$events` stream
/// (stream-protocol `{type:'emit', event, args}`; the client's session
/// controller listens with `(sessionId, running)`).
fn session_status_frame(session_id: &str, running: bool) -> Value {
    json!({
        "type": "emit",
        "event": "api-session/status",
        "args": [session_id, running],
    })
}

/// One `api-session/activity` emit frame for the `$events` stream (the
/// client's session controller listens with `(sessionId, updatedAt)`). The
/// list row's `updatedAt` — epoch ms, which dates the row and sorts the
/// list — moves only on this event, and only forward; the client re-pulls
/// the list itself only on reconnect. The bridge is the only emitter.
fn session_activity_frame(session_id: &str, updated_at_ms: i64) -> Value {
    json!({
        "type": "emit",
        "event": "api-session/activity",
        "args": [session_id, updated_at_ms],
    })
}

/// One `api-session/error` emit frame for the `$events` stream (the client's
/// session controller listens with `(sessionId, message)` and records it on
/// a materialized Session as `lastAgentError`; the overview plugin keeps its
/// own copy). Emitted when a turn settles with the runtime's `error` /
/// `failed` status — the turn the mapper closes as `turn/end {kind:'error'}`
/// — so a stop the user must retry or abandon is a session-level fact, not
/// only a transcript row: the global overview files such sessions under 待介入.
fn session_error_frame(session_id: &str, message: &str) -> Value {
    json!({
        "type": "emit",
        "event": "api-session/error",
        "args": [session_id, message],
    })
}

/// The caller-visible failure text of a turn that ended in `error` /
/// `failed`: the runtime's `turn.error`, or a fixed line when the record
/// carries none (the grouping reads presence, the text is a tooltip).
fn turn_error_message(envelope: &Value) -> String {
    turn_error_text(envelope.pointer("/payload/turn"))
}

/// The settled turn's `ended_at` from a `turn.completed` / `turn.failed`
/// envelope, as epoch ms: the moment the runtime stamped the thread, taken
/// from the envelope so the row does not depend on the bridge's own clock.
fn turn_ended_at_ms(envelope: &Value) -> Option<i64> {
    epoch_ms(envelope.pointer("/payload/turn/ended_at")?.as_str()?)
}

/// What [`ingest`] did with one envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lifecycle {
    /// The session's `running` after the envelope.
    pub running: bool,
    /// A `turn.started` this process had not yet taken: the caller re-arms
    /// what a new turn owes (the waterfall watcher).
    pub started: bool,
}

/// Fold one envelope of `session_id`'s event tail into the session's state
/// and announce it. `None` for an envelope that moves no turn boundary. Every
/// reader of the tail calls this — the follow loop and the background
/// waterfall watcher — and a boundary the session already took (the same
/// thread `seq`) announces nothing and runs no boundary work; only its
/// `running` is reported, for the reader's own bookkeeping. An accepted
/// boundary announces the `running` flip, and at a turn's end the row's stamp
/// (forward only) and a failure's text, then refreshes the control
/// projections — the title, context pressure and agent activity a turn's
/// start or settlement moved. Returns the lifecycle facts for an accepted
/// envelope and for a duplicate alike.
pub async fn ingest(host: &HostState, session_id: &str, envelope: &Value) -> Option<Lifecycle> {
    let event = envelope
        .get("event")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let started = match event {
        "turn.started" => true,
        "turn.completed" | "turn.failed" => false,
        _ => return None,
    };
    let frames = {
        let mut states = host.session_states.lock().await;
        let state = states.entry(session_id.to_string()).or_default();
        let seq = envelope.get("seq").and_then(Value::as_u64);
        if seq.is_some_and(|seq| state.last_seq.is_some_and(|last| seq <= last)) {
            return Some(Lifecycle {
                running: state.running.unwrap_or(false),
                started: false,
            });
        }
        state.last_seq = seq.or(state.last_seq);
        state.folded_at = Some(Instant::now());
        state.observed = true;
        state.running = Some(started);
        let mut frames = vec![session_status_frame(session_id, started)];
        if started {
            // A new turn supersedes the last one's failure.
            state.last_error = None;
        } else {
            let stamp =
                turn_ended_at_ms(envelope).unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
            if state.updated_at_ms.is_none_or(|at| stamp > at) {
                state.updated_at_ms = Some(stamp);
                frames.push(session_activity_frame(session_id, stamp));
            }
            // Announced on every failed end, never deduplicated: a retry
            // that fails with the same text is a new stop.
            if turn_end_reason(envelope.pointer("/payload/turn")) == Some("error") {
                let message = turn_error_message(envelope);
                state.last_error = Some(message.clone());
                frames.push(session_error_frame(session_id, &message));
            } else {
                state.last_error = None;
            }
        }
        frames
    };
    // Sent outside the lock: a stalled sink parks a send, and no ingest may
    // wait on it.
    for frame in frames {
        host.push_event_frame(frame).await;
    }
    if !started {
        // The turn may have written files: the `@` index is stale until the
        // next walk.
        host.reference_index.invalidate();
    }
    sessions::push_control_projection(host, session_id).await;
    Some(Lifecycle {
        running: started,
        started,
    })
}

/// How a seed's `running` is announced.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Announce {
    /// Only a correction of a value this process already held: a first
    /// observation reaches the client through the row the read produced.
    Correction,
    /// Always: the follow stream is the client's own reconcile, and a
    /// session whose turn another client started while nothing observed it
    /// must read as running the moment it is opened.
    Always,
}

/// Fold a runtime read into the state: `running` from the read's verdict,
/// the last settled turn's `stamp` and its failure (`None` clears a failure
/// a newer turn superseded; the stamp only moves forward). A read that began
/// before the session's last fold — an ingested envelope, or a seed whose
/// read began later — carries older facts than that fold and changes
/// nothing. Returns the session's `running` after the fold.
async fn seed(
    host: &HostState,
    session_id: &str,
    running: bool,
    stamp: Option<i64>,
    error: Option<&str>,
    read_started: Instant,
    announce: Announce,
) -> bool {
    let frame = {
        let mut states = host.session_states.lock().await;
        let state = states.entry(session_id.to_string()).or_default();
        if state.folded_at.is_some_and(|at| at > read_started) {
            return state.running.unwrap_or(false);
        }
        state.folded_at = Some(read_started);
        if let Some(stamp) = stamp {
            if state.updated_at_ms.is_none_or(|at| stamp > at) {
                state.updated_at_ms = Some(stamp);
            }
        }
        state.last_error = error.map(str::to_string);
        let changed = state.running != Some(running);
        state.running = Some(running);
        (changed && announce == Announce::Correction || announce == Announce::Always)
            .then(|| session_status_frame(session_id, running))
    };
    if let Some(frame) = frame {
        host.push_event_frame(frame).await;
    }
    running
}

/// Seed from `/v1/threads/summary` rows: the row's `latest_turn_status` is
/// the runtime's running verdict (a thread with no turn is not running).
/// A row whose read began before the session's last fold changes nothing,
/// and its list row carries the state's value. Returns each row's `running`
/// for the list rows to carry. One lock for the whole page; the frames a
/// correction owes follow after it.
pub async fn seed_summaries<'a>(
    host: &HostState,
    rows: impl Iterator<Item = (&'a str, Option<&'a str>)>,
    read_started: Instant,
) -> HashMap<String, bool> {
    let (running_by_id, frames) = {
        let mut states = host.session_states.lock().await;
        let mut frames = Vec::new();
        let running_by_id = rows
            .map(|(id, latest_turn_status)| {
                let running = latest_turn_status.is_some_and(is_running_status);
                let state = states.entry(id.to_string()).or_default();
                if state.folded_at.is_none_or(|at| at <= read_started) {
                    if state.running.is_some_and(|held| held != running) {
                        frames.push(session_status_frame(id, running));
                    }
                    state.running = Some(running);
                    state.folded_at = Some(read_started);
                }
                (id.to_string(), state.running.unwrap_or(running))
            })
            .collect::<HashMap<_, _>>();
        (running_by_id, frames)
    };
    for frame in frames {
        host.push_event_frame(frame).await;
    }
    running_by_id
}

/// Seed from a thread detail read: the open turn is the running verdict, and
/// the last turn — when settled — stamps the row and carries its failure.
/// A follow snapshot announces its `running` whatever the bridge held (see
/// [`Announce::Always`]); every other read announces only a correction.
/// Returns the session's `running` after the fold.
pub async fn seed_detail(
    host: &HostState,
    session_id: &str,
    detail: &Value,
    read_started: Instant,
    announce: Announce,
) -> bool {
    let turns = detail.get("turns").and_then(Value::as_array);
    let running = turns.is_some_and(|turns| {
        turns.iter().rev().any(|turn| {
            turn.get("status")
                .and_then(Value::as_str)
                .is_some_and(is_running_status)
        })
    });
    let (stamp, error) = match turns.and_then(|turns| turns.last()) {
        // An open turn supersedes the previous failure; nothing settled yet.
        Some(turn)
            if turn
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(is_running_status) =>
        {
            (None, None)
        }
        Some(turn) => {
            let failed = turn_end_reason(Some(turn)) == Some("error");
            (
                turn.get("ended_at")
                    .and_then(Value::as_str)
                    .and_then(epoch_ms),
                failed.then(|| turn_error_text(Some(turn))),
            )
        }
        None => (None, None),
    };
    seed(
        host,
        session_id,
        running,
        stamp,
        error.as_deref(),
        read_started,
        announce,
    )
    .await
}

/// Whether `values` differ from the projection last recorded for the
/// session, recording them when they do: the control push a turn boundary
/// owes is skipped when the client already holds these values (the baseline
/// carried them, or the other reader's boundary just pushed them).
pub async fn record_projection(host: &HostState, session_id: &str, values: &Value) -> bool {
    let mut states = host.session_states.lock().await;
    let state = states.entry(session_id.to_string()).or_default();
    if state.last_projection.as_ref() == Some(values) {
        return false;
    }
    state.last_projection = Some(values.clone());
    true
}

/// The `$events` frames a newly opened sink is owed for what it missed while
/// no sink was open (a page reload, the overview's own failure marks): per
/// session, by id, the `running` flag of a session the bridge saw run, the
/// row's stamp, and the failure of a session not running now. The client
/// takes a value it already holds as a no-op.
pub async fn replay_frames(host: &HostState) -> Vec<Value> {
    let states = host.session_states.lock().await;
    let mut ids = states.keys().collect::<Vec<_>>();
    ids.sort();
    let mut frames = Vec::new();
    for id in ids {
        let Some(state) = states.get(id) else {
            continue;
        };
        let id = id.as_str();
        if state.observed {
            if let Some(running) = state.running {
                frames.push(session_status_frame(id, running));
            }
        }
        if let Some(updated_at_ms) = state.updated_at_ms {
            frames.push(session_activity_frame(id, updated_at_ms));
        }
        if state.running != Some(true) {
            if let Some(error) = &state.last_error {
                frames.push(session_error_frame(id, error));
            }
        }
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Found in the desktop: a session idle for a week ran a turn and the
    /// sidebar kept dating it "7 days ago" — the row's `updatedAt` moves
    /// only on `api-session/activity`, which the bridge never emitted. The
    /// stamp is the envelope's own `ended_at`, not the bridge's clock.
    #[test]
    fn turn_end_envelope_dates_the_activity_frame() {
        let envelope = json!({
            "event": "turn.completed",
            "payload": { "turn": { "id": "turn_a", "ended_at": "2026-12-23T04:41:51.019Z" } }
        });
        assert_eq!(turn_ended_at_ms(&envelope), Some(1_798_000_911_019));
        assert_eq!(
            turn_ended_at_ms(&json!({ "event": "turn.completed" })),
            None
        );
        assert_eq!(
            session_activity_frame("thr_a", 1_798_000_911_019),
            json!({
                "type": "emit",
                "event": "api-session/activity",
                "args": ["thr_a", 1_798_000_911_019_i64],
            })
        );
    }

    /// One running rule for every reader: the list row's `latest_turn_status`
    /// and the detail's open turn agree with the lifecycle envelopes. The
    /// status frame's args are `(sessionId, running)` — the order is the
    /// client's protocol, not taste.
    #[test]
    fn the_running_rule_and_the_status_frame_are_shared() {
        for status in ["in_progress", "queued"] {
            assert!(is_running_status(status), "{status}");
        }
        for status in [
            "completed",
            "failed",
            "error",
            "interrupted",
            "canceled",
            "",
        ] {
            assert!(!is_running_status(status), "{status}");
        }
        assert_eq!(
            session_status_frame("thr_1", true),
            json!({"type": "emit", "event": "api-session/status", "args": ["thr_1", true]})
        );
        assert_eq!(
            session_status_frame("thr_1", false),
            json!({"type": "emit", "event": "api-session/status", "args": ["thr_1", false]})
        );
    }

    #[test]
    fn a_failed_turn_relays_its_error_text_on_the_client_error_channel() {
        // The contract the client session controller listens on: args are
        // `(sessionId, message)`. The text is the runtime's own `turn.error`
        // trimmed; a record without one still relays (the overview groups on
        // presence) with a fixed line instead of an empty tooltip.
        assert_eq!(
            session_error_frame("thr_1", "provider 502"),
            json!({"type": "emit", "event": "api-session/error", "args": ["thr_1", "provider 502"]})
        );
        let failed = json!({ "payload": { "turn": { "status": "failed", "error": "  quota exhausted\n" } } });
        assert_eq!(turn_error_message(&failed), "quota exhausted");
        let bare = json!({ "payload": { "turn": { "status": "error" } } });
        assert_eq!(turn_error_message(&bare), "turn failed");
    }
}
