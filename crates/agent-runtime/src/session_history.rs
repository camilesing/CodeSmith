//! Bridge the production `Session` transcript onto the framework-core
//! [`ChatHistory`].
//!
//! The framework-core [`ChatHistory`] trait (LangChain `Memory` analog, in
//! `codesmith-agent`) is the executor's transcript view: an `AgentExecutor`
//! reads prior turns via [`ChatHistory::messages`] and appends assistant turns
//! and tool results via [`ChatHistory::push`]. The production [`Session`] in
//! this crate owns the real conversation bytes (`session.messages`) alongside
//! compaction / working-set / cycle state. [`SessionChatHistory`] closes that
//! gap: it borrows a `&mut Session` and exposes the `messages` vec through the
//! trait, so a framework executor sees the (already-compacted) message list the
//! host owns.
//!
//! This is the third and last host→framework bridge (after `ToolSpecAdapter`
//! and `CallbackBridge`) — the "land the bridge" step of ROADMAP §E. The
//! production `Engine` migration onto `AgentExecutor` is done (slice 20 §E
//! cutover): `Engine::handle_send_message` constructs this adapter per turn
//! and passes it to `HostAgentExecutor`.
//!
//! ## Scope
//!
//! `ChatHistory` only exposes the `messages` vec; compaction / working_set /
//! cycle state stay on `Session` and are reached by the host executor's
//! guardrails directly, not through this trait. [`ChatHistory::push`] is a pure
//! `session.messages.push` — it deliberately does **not** run working-set
//! observation; that is a host guardrail's job, not the memory adapter's
//! (consistent with `codesmith_agent::memory`'s module docs: "compaction /
//! summarization is out of scope here").
//!
//! See `ARCHITECTURE.md` ("Framework-core agent seam") and `ROADMAP.md` §E.

use codesmith_agent::memory::ChatHistory;
use tokio::sync::mpsc;

use crate::events::Event;
use crate::models::Message;
use crate::session::Session;

/// A [`ChatHistory`] backed by a borrowed [`Session`]'s `messages` vec.
///
/// Construct one per run with `&mut session`; the executor mutates the
/// transcript in place through the trait, so the host keeps ownership of where
/// the bytes live. The borrow ties the adapter to the caller's session for the
/// run's duration (matching [`AgentExecutor::run`](codesmith_agent::executor::AgentExecutor::run)'s
/// `&'a mut dyn ChatHistory`).
pub struct SessionChatHistory<'a> {
    session: &'a mut Session,
    /// UI event channel for `Event::SessionUpdated` on each push (slice 20 §E).
    /// `None` in embeds/tests that don't surface session updates — the
    /// executor's ~73 existing tests use [`new`](Self::new) (=> `None`) and are
    /// unchanged. `Some` in the production wire-in
    /// ([`new_with_event_tx`](Self::new_with_event_tx)) so every
    /// assistant/tool-result/steer/LSP push refreshes the host UI.
    event_tx: Option<mpsc::Sender<Event>>,
    /// Mod-registered message projections (session log folds). `None` when
    /// no extension runtime is wired (embeds/tests). `push` folds each
    /// appended message; `replace_all` / `clear` refold from the new
    /// transcript — the projection state is always "fold of the log".
    projection_hub: Option<codesmith_agent::extension::MessageProjectionHubArc>,
}

impl<'a> SessionChatHistory<'a> {
    /// Best-effort `Event::TranscriptRebuilt` for the log's most recent
    /// rebuild record (drop-on-full matches the `push` precedent).
    fn emit_transcript_rebuilt(&self) {
        let Some(tx) = &self.event_tx else {
            return;
        };
        if let Some(record) = self.session.messages.last_rebuild() {
            let _ = tx.try_send(Event::TranscriptRebuilt {
                reason: record.reason.to_string(),
                before: record.before,
                after: record.after,
            });
        }
    }

    /// Borrow a `Session`'s transcript for use as a [`ChatHistory`], with no
    /// `SessionUpdated` emission on push (embed/test path — unchanged behavior
    /// for the executor's existing tests).
    #[must_use]
    pub fn new(session: &'a mut Session) -> Self {
        Self {
            session,
            event_tx: None,
            projection_hub: None,
        }
    }

    /// Attach the message-projection hub (production wire-in; `None`
    /// leaves the adapter fold-free for embeds/tests).
    #[must_use]
    pub fn with_projection_hub_if_some(
        mut self,
        hub: Option<codesmith_agent::extension::MessageProjectionHubArc>,
    ) -> Self {
        self.projection_hub = hub;
        self
    }

    /// Rebuild every projection from the post-replacement transcript
    /// (wholesale replacement: `clear` / `replace_all`).
    fn refold_projections(&self) {
        if let Some(hub) = &self.projection_hub {
            hub.refold_all(&self.session.messages);
        }
    }

    /// Like [`new`](Self::new) but emits `Event::SessionUpdated` on every
    /// [`ChatHistory::push`] (production wire-in path). The host's
    /// `emit_session_updated().await` still runs once pre-turn for a guaranteed
    /// refresh; this covers the N mid-turn pushes (assistant, tool-result,
    /// steer, LSP flush) so the UI tracks the transcript live.
    #[must_use]
    pub fn new_with_event_tx(
        session: &'a mut Session,
        event_tx: Option<mpsc::Sender<Event>>,
    ) -> Self {
        Self {
            session,
            event_tx,
            projection_hub: None,
        }
    }
}

impl<'a> ChatHistory for SessionChatHistory<'a> {
    fn messages(&self) -> Vec<Message> {
        self.session.messages.to_vec()
    }

    fn push(&mut self, message: Message) {
        // Message projections fold the appended message BEFORE the move
        // into the transcript (the fold takes the message by reference).
        if let Some(hub) = &self.projection_hub {
            hub.fold_message(&message);
        }
        // `Session::add_message` is a plain `push` (no side effects); call it
        // for parity with the rest of the engine, which routes message appends
        // through `add_message`.
        self.session.add_message(message);
        // Best-effort UI refresh (slice 20 §E). `try_send` (sync, not
        // `.await`) because `ChatHistory::push` is a sync trait method.
        // Drop-on-full is acceptable: `handle_send_message` keeps a reliable
        // `emit_session_updated` both pre-turn and right before `TurnComplete`
        // — the turn-end one is what a host's session write-back reads
        // (`TurnComplete` itself carries no transcript).
        if let Some(tx) = &self.event_tx {
            let _ = tx.try_send(Event::SessionUpdated {
                session_id: self.session.id.clone(),
                messages: self.session.messages.snapshot(),
                system_prompt: self.session.system_prompt.clone(),
                model: self.session.model.clone(),
                workspace: self.session.workspace.clone(),
            });
        }
    }

    fn clear(&mut self) {
        // Empty wholesale replacement through the audited rebuild — the
        // AppendLog store has no in-place `clear`.
        self.session.rebuild_transcript(
            codesmith_session::zones::RebuildReason::TraitClear,
            Vec::new(),
        );
        self.refold_projections();
        self.emit_transcript_rebuilt();
    }

    /// Atomic transcript replacement routed through the audited
    /// [`Session::rebuild_transcript`], so mid-run compaction / recovery
    /// paths that only hold `&mut dyn ChatHistory` still land in the
    /// AppendLog's rebuild record. One `SessionUpdated` + one
    /// `TranscriptRebuilt` for the whole swap (the clear+repush pattern
    /// this replaces fired none, or N).
    fn replace_all(&mut self, reason: &'static str, messages: Vec<Message>) {
        self.session.rebuild_transcript(
            codesmith_session::zones::RebuildReason::Runtime(reason),
            messages,
        );
        self.refold_projections();
        self.emit_transcript_rebuilt();
        if let Some(tx) = &self.event_tx {
            let _ = tx.try_send(Event::SessionUpdated {
                session_id: self.session.id.clone(),
                messages: self.session.messages.snapshot(),
                system_prompt: self.session.system_prompt.clone(),
                model: self.session.model.clone(),
                workspace: self.session.workspace.clone(),
            });
        }
    }

    fn len(&self) -> usize {
        self.session.messages.len()
    }

    /// Journaled in order with the messages (round-9 TODO-59) when the
    /// session keeps a journal; a no-op otherwise.
    fn record_request(&mut self, request: &crate::models::MessageRequest) {
        self.session.messages.record_request(request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ContentBlock;
    use std::path::PathBuf;

    fn fresh_session() -> Session {
        Session::new(
            "mock-v0".to_string(),
            PathBuf::from("/tmp/codesmith-test"),
            false,
            false,
            PathBuf::from("/tmp/codesmith-test/notes.md"),
            PathBuf::from("/tmp/codesmith-test/mcp.json"),
        )
    }

    fn user_text(text: &str) -> Message {
        Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
        }
    }

    #[test]
    fn session_history_backs_session_messages() {
        let mut sess = fresh_session();
        let mut hist = SessionChatHistory::new(&mut sess);
        assert!(hist.is_empty());
        hist.push(user_text("hello"));
        hist.push(user_text("world"));
        assert_eq!(hist.len(), 2);
        assert_eq!(hist.messages().len(), 2);

        // The pushes landed on the underlying Session — proof of real
        // delegation, not a copy.
        assert_eq!(sess.messages.len(), 2);
        assert_eq!(sess.messages[0].role, "user");
        assert_eq!(sess.messages[1].role, "user");
    }

    #[test]
    fn session_history_clear_empties_session() {
        let mut sess = fresh_session();
        let mut hist = SessionChatHistory::new(&mut sess);
        hist.push(user_text("x"));
        assert!(!hist.is_empty());
        hist.clear();
        assert!(hist.is_empty());
        // Clear propagated to the Session.
        assert!(sess.messages.is_empty());
    }

    #[test]
    fn push_folds_and_replace_refolds_projections() {
        use codesmith_agent::extension::{
            MessageFoldFn, MessageProjectionHub, MessageProjectionHubArc,
        };
        use serde_json::json;
        use std::sync::Arc;

        let hub: MessageProjectionHubArc = Arc::new(MessageProjectionHub::new());
        let fold: MessageFoldFn = Arc::new(|state, m| {
            let n = state.get("users").and_then(|v| v.as_u64()).unwrap_or(0)
                + u64::from(m.role == "user");
            Ok(json!({ "users": n }))
        });
        hub.register("m", "stats", json!({ "users": 0 }), fold)
            .unwrap();

        let mut sess = fresh_session();
        {
            let mut hist =
                SessionChatHistory::new(&mut sess).with_projection_hub_if_some(Some(hub.clone()));
            hist.push(user_text("one"));
            hist.push(Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::Text {
                    text: "hi".to_string(),
                    cache_control: None,
                }],
            });
            hist.push(user_text("two"));
            assert_eq!(hub.state("m", "stats"), Some(json!({ "users": 2 })));

            // Wholesale replacement refolds from the new transcript — the
            // state is "fold of the log", not "fold of what I saw".
            hist.replace_all("test", vec![user_text("a"), user_text("b"), user_text("c")]);
            assert_eq!(hub.state("m", "stats"), Some(json!({ "users": 3 })));
        }
        // And a plain clear refolds over the (now empty) transcript.
        let mut hist =
            SessionChatHistory::new(&mut sess).with_projection_hub_if_some(Some(hub.clone()));
        hist.clear();
        assert_eq!(hub.state("m", "stats"), Some(json!({ "users": 0 })));
    }
}
