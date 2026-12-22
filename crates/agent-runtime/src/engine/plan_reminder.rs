//! Plan-mode runtime reminder: the plan contract restated at the request
//! seam, so its rules sit in recent context instead of only in the pinned
//! (cache-stable) mode prompt.
//!
//! Why this exists. `prompts/modes/plan.md` is part of the frozen system
//! prefix — correct for cache stability, but a rule stated once, far back,
//! reads as advice: a plan-mode investigation that spanned three modules of
//! one monorepo swept them serially and never opened a read-only sub-agent,
//! with the fan-out rule in the system prompt the whole time. The reference
//! harness (ZCode) delivers the same rules as a per-request reminder —
//! full text on entry, sparsely after — and this module mirrors both its
//! seam and its shape: a user-role `<codesmith:runtime_event>` pushed before
//! each step's request (the same seam as the LSP / verdict / deliverables
//! notes), carrying a numbered four-phase workflow whose Phase 1 *mandates*
//! parallel read-only `explore` children — with the 1-vs-many judgement
//! spelled out and the child budget rendered from the session's configured
//! cap — rather than a conditional fan-out rule the model has to trigger by
//! first sizing the investigation. The conditional form was tried in the
//! field: the rule was in recent context from the first request, the agent
//! tools were in the surface, and the model still swept 54 read-only calls
//! in 27 steps without opening a child.
//!
//! Lifecycle, stated once because there is deliberately no reminder
//! framework here (a second reminder should generalize this module, not
//! copy it):
//!
//! * The decision is derived *statelessly* from the transcript each step —
//!   no engine-held counter to keep in sync — and costs one owned
//!   transcript snapshot per plan-mode step, the same seam where the
//!   request snapshot is taken anyway.
//! * The message is **durable**: it lands on the append-only transcript
//!   (mirrored by `Event::SessionUpdated`, persisted with the session,
//!   replayable on resume), which is what "model-visible means logged"
//!   requires. Never the system prompt, so the prefix cache is unaffected.
//! * Cadence is counted in *real user turns* — user-role messages carrying
//!   text, with tool results and engine notes excluded (see
//!   [`is_real_user_turn`]) — matching the reference harness's
//!   `TURNS_BETWEEN_ATTACHMENTS` / `FULL_REMINDER_EVERY_N_ATTACHMENTS` (5/5).
//! * The child budget is the host's configured sub-agent cap
//!   (`[subagents].max_concurrent`, preset `max_subagents`) — the same number
//!   `SubAgentManager` enforces, so the note cannot advertise more children
//!   than the pool admits. When the turn's request surface carries no
//!   `agent_open` (sub-agents disabled, a tier without them, an allowlist
//!   that removed it), Phase 1 renders *without* the fan-out mandate: the
//!   note never names a tool the model cannot call.
//!
//! Known limitations (deliberate):
//!
//! * Compaction can summarize older reminders away; the count then restarts
//!   from the last surviving reminder and the next one arrives sooner than
//!   the cadence intends. Self-healing and bounded by the cadence.
//! * A reminder raises compliance; it cannot *force* fan-out. The cadence is
//!   per real user turn, so one long investigation turn — many model steps,
//!   the shape that failed the field run — is steered once at entry and only
//!   re-steered on the fifth turn. Of the two rungs that were unbuilt
//!   here, (1) an evidence-driven steer derived statelessly from the
//!   transcript is now built *outside* plan mode as the fan-out nudge
//!   ([`note_fanout_reminder`]: a serial read-only sweep is the evidence);
//!   (2) a dry-run gate logging the calls a refusal would have blocked is
//!   still unbuilt. Both are engine interventions, not prompt shape.
//! * Real user turns are classified by shape, not by a provenance flag the
//!   transcript does not carry: a user message that itself begins with an
//!   XML block (`<…>`) is read as an engine note and not counted. The test
//!   module pins every shape this rule recognizes.
//! * This module is the rule sheet's one copy: `prompts/modes/plan.md`,
//!   `enter_plan_mode`'s result text, and the tool-side pointer all point
//!   here. A host that runs a turn loop without [`note_plan_reminder`]
//!   therefore leaves plan mode with the pointer and no rules — production
//!   wires it in `HostAgentExecutor`'s pre-request seam.

use codesmith_agent::memory::ChatHistory;
use codesmith_agent::models::{ContentBlock, Message};

use super::RUNTIME_EVENT_PREFIX;
use super::runtime_event::{RuntimeEventKind, runtime_event_frame};
use crate::mode::AppMode;

/// Real user turns that must pass before the reminder repeats.
pub const TURNS_BETWEEN_PLAN_REMINDERS: usize = 5;

/// Every Nth plan reminder is the full text (#1, #6, #11, …); the rest are
/// the sparse recap. Mirrors the reference harness's rotation.
pub const FULL_EVERY_N_PLAN_REMINDERS: u32 = 5;

/// Runtime-event kind of a plan-mode reminder.
pub const PLAN_REMINDER_KIND: &str = "plan_mode";
/// Runtime-event kind of the one-shot "you have exited plan mode" note.
pub const PLAN_EXIT_REMINDER_KIND: &str = "plan_mode_exit";

/// The sub-agent tool whose presence in a turn's request surface decides
/// whether Phase 1 carries the fan-out mandate. The rendered text and the
/// host's availability check must agree on this name — they read it from
/// here.
pub const AGENT_OPEN_TOOL_NAME: &str = "agent_open";

/// Render the authoritative plan-mode rule sheet — the mode prompt
/// (`prompts/modes/plan.md`), `enter_plan_mode`'s result text, and the
/// tool-side pointer all point here rather than repeating the workflow, so
/// there is exactly one copy to keep true.
///
/// `subagent_cap` is the session's configured sub-agent cap when
/// `agent_open` is in the turn's request surface, `None` otherwise. The
/// `None` form renders Phase 1 without the fan-out mandate — a note that
/// told the model to call a tool it cannot see would be a lie, and the
/// reference harness's Phase 1 is exactly the part that depends on the
/// surface.
pub fn plan_reminder_full(subagent_cap: Option<usize>) -> String {
    let phase_one = match subagent_cap {
        Some(cap) => format!(
            "### Phase 1: Initial Understanding\n\n\
             Goal: understand the request and the code it touches before proposing anything — \
             search for existing functions, utilities, and patterns to reuse rather than \
             proposing new code. **Critical: in this phase you should only use the `explore` \
             sub-agent type for the codebase sweep.**\n\n\
             **Launch up to {cap} `explore` agents IN PARALLEL** — every `agent_open` call in a \
             single message (`agent_type: \"explore\"`), then `agent_eval` each session for its \
             findings.\n\
             - Use 1 agent when the task is isolated to known files, the user already named the \
             paths, or the change is small.\n\
             - Use several when the scope is uncertain, several modules, services, or \
             directories are in play (several areas inside one repository count), or you need \
             the existing patterns before planning.\n\
             - {cap} is the ceiling and usually 1 is enough — quality over quantity.\n\
             - Give each agent a distinct focus: one maps the existing implementation, one the \
             related components and callers, one the tests.\n\n\
             Do not grind through those areas serially yourself; that is what the session tools \
             are for. A single module or a one-file question is your own work — do not fan it \
             out. A second repository must be trusted with `/trust add <path>` first, then \
             passed as the child's `cwd`."
        ),
        None => "### Phase 1: Initial Understanding\n\n\
             Goal: understand the request and the code it touches before proposing anything — \
             search for existing functions, utilities, and patterns to reuse rather than \
             proposing new code. The codebase sweep is your own work here: `grep_files` / \
             `file_search` to locate, `read_file` for the files that matter, staying inside the \
             areas the request actually touches."
            .to_string(),
    };
    format!(
        "## Plan Mode\n\n\
         Plan mode is active. The user wants a plan before implementation: you MUST NOT make \
         any edits, run any non-readonly tools, or otherwise change the system. This restates \
         the contract the user selected and supersedes any other instructions you have \
         received.\n\n\
         {phase_one}\n\n\
         ### Phase 2: Design\n\n\
         Design the approach from the Phase 1 findings. Weigh the perspectives the task type \
         rewards — a new feature: simplicity vs performance vs maintainability; a bug fix: root \
         cause vs workaround vs prevention; a refactor: minimal change vs clean architecture — \
         and keep the plan concrete enough to execute: the files to touch, the shape of the \
         change, and the open choices.\n\n\
         ### Phase 3: Review\n\n\
         Read the critical files yourself to check the plan against the code — this is where \
         your own reads belong. Use `request_user_input` to close what is still open: a \
         requirement, or a choice between approaches. Do not guess at intent; ask while it is \
         cheap.\n\n\
         ### Phase 4: Present the plan\n\n\
         Persist the plan with `write_plan_file`, present it with `update_plan` (the plan is \
         rendered for review), and end the mode with `exit_plan_mode`, which asks the user for \
         approval. A turn ends by asking the user with `request_user_input` (clarifications, or \
         choosing between approaches) or by presenting the plan. Never ask \"is this plan \
         okay?\" in text or through `request_user_input` — only `exit_plan_mode` requests plan \
         approval."
    )
}

/// The recap injected between full reminders: the phase frame, not the whole
/// sheet — the reference harness's sparse form names its workflow too, which
/// is what keeps Phase 1 salient deep into a long turn.
pub fn plan_reminder_sparse(subagent_cap: Option<usize>) -> String {
    let phase_one = match subagent_cap {
        Some(cap) => format!(
            "Phase 1 fans out up to {cap} read-only `explore` sub-agent sessions in one message \
             (then `agent_eval` each)"
        ),
        None => "Phase 1 maps the code".to_string(),
    };
    format!(
        "Plan mode still active (full instructions earlier in this conversation): read-only, no \
         edits. Follow the 4-phase workflow — {phase_one}; Phase 2 designs; Phase 3 reviews; \
         Phase 4 presents. End turns with `request_user_input` (clarify) or `update_plan` / \
         `exit_plan_mode` (plan)."
    )
}

/// The one-shot note after the session leaves plan mode, so the model knows
/// writing is permitted again (the user-switch exit route has no other
/// signal — an approved plan has the REPL's implementation kickoff).
pub const PLAN_MODE_EXIT_REMINDER: &str = "\
## Exited Plan Mode

You have exited plan mode. You can now make edits, run tools, and take actions.";

/// Which reminder the transcript says is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanReminder {
    Full,
    Sparse,
    Exited,
}

impl PlanReminder {
    /// Render this reminder's body. `subagent_cap` follows
    /// [`plan_reminder_full`]'s contract: `Some(cap)` only when the turn's
    /// request surface carries `agent_open`.
    #[must_use]
    pub fn body(self, subagent_cap: Option<usize>) -> String {
        match self {
            Self::Full => plan_reminder_full(subagent_cap),
            Self::Sparse => plan_reminder_sparse(subagent_cap),
            Self::Exited => PLAN_MODE_EXIT_REMINDER.to_string(),
        }
    }
}

/// Build the `<codesmith:runtime_event kind="plan_mode">` user message.
///
/// Role is `"user"`, not `"system"`: strict chat templates (vLLM serving
/// Qwen3, among others) require any system message to be `messages[0]`, and
/// a mid-conversation system message breaks the whole turn — the same
/// constraint that shaped the sub-agent completion and verdict notes.
pub fn plan_reminder_runtime_message(
    reminder: PlanReminder,
    subagent_cap: Option<usize>,
) -> Message {
    let kind = match reminder {
        PlanReminder::Full | PlanReminder::Sparse => RuntimeEventKind::PlanMode,
        PlanReminder::Exited => RuntimeEventKind::PlanModeExit,
    };
    Message {
        role: "user".to_string(),
        content: vec![ContentBlock::Text {
            text: runtime_event_frame(kind, &format!("\n\n{}", reminder.body(subagent_cap))),
            cache_control: None,
        }],
    }
}

/// Push the due reminder, if any. No-op outside plan mode (except the
/// one-shot exit note) and inside the cadence window. `subagent_cap` is the
/// host's configured sub-agent cap when the turn's request surface carries
/// `agent_open`, `None` otherwise (see [`plan_reminder_full`]).
pub(crate) fn note_plan_reminder(
    history: &mut dyn ChatHistory,
    mode: AppMode,
    plan_active: bool,
    subagent_cap: Option<usize>,
) {
    let due = plan_reminder_due(&history.messages(), mode, plan_active);
    if let Some(reminder) = due {
        history.push(plan_reminder_runtime_message(reminder, subagent_cap));
    }
}

/// Runtime-event kind of the sub-agent fan-out nudge.
pub const FANOUT_REMINDER_KIND: &str = "subagent_fanout";

/// Read-only calls a turn may make on its own, since the user's last message,
/// before the fan-out nudge is owed. Six is past "I am reading the three
/// files this touches" and into a sweep; the field failure this module
/// exists for ran to 54.
pub const FANOUT_SWEEP_THRESHOLD: usize = 6;

/// The read-only tools whose calls count as the parent doing the sweep
/// itself. A shell call does not: `git status` and a test run are not
/// evidence of an un-split investigation.
const SWEEP_TOOLS: &[&str] = &["read_file", "grep_files", "file_search", "list_dir"];

/// How many read-only calls the current turn has made on its own, and
/// whether it is still eligible for the nudge: `Some(reads)` when the user's
/// last message is followed by no earlier nudge, `None` otherwise. A spawn
/// does not retire the turn: the hybrid — one child for an area, and the
/// parent's own batch of reads for the rest — is the field failure this
/// nudge exists for (an `agent_open` + 3 `read_file` + 2 `grep_files`
/// message, 43 KB swept before the model saw any of it, and no nudge because
/// the spawn had retired the window). Statelessly derived, like
/// [`plan_reminder_due`].
fn fanout_sweep(messages: &[Message]) -> Option<usize> {
    let start = messages
        .iter()
        .rposition(is_real_user_turn)
        .map_or(0, |index| index + 1);
    let mut reads = 0usize;
    for message in &messages[start..] {
        for block in &message.content {
            match block {
                ContentBlock::Text { text, .. }
                    if message.role == "user"
                        && text.contains(&format!("kind=\"{FANOUT_REMINDER_KIND}\"")) =>
                {
                    return None;
                }
                ContentBlock::ToolUse { name, .. } if message.role == "assistant" => {
                    if SWEEP_TOOLS.contains(&name.as_str()) {
                        reads += 1;
                    }
                }
                _ => {}
            }
        }
    }
    Some(reads)
}

/// Whether the fan-out nudge is owed this step: the read count that owes it,
/// `None` when nothing is owed.
///
/// Only where nothing else already mandates delegation: outside the plan
/// contract (plan mode has its own reminder, and its sheet mandates Phase-1
/// fan-out) and outside coordinator mode (the Router delegates by design).
/// There, a turn that has made [`FANOUT_SWEEP_THRESHOLD`] read-only calls of
/// its own since the user's last message is owed one nudge, whether or not it
/// also opened a child — a child for one area does not cover its own batch
/// for another. Whether the turn *can* fan out is the caller's check: the note is
/// only ever pushed with a cap, which the executor only holds when the
/// request surface carries `agent_open`.
#[must_use]
pub fn fanout_nudge_owed(messages: &[Message], mode: AppMode, plan_active: bool) -> Option<usize> {
    if plan_active || !matches!(mode, AppMode::Agent | AppMode::Yolo) {
        return None;
    }
    fanout_sweep(messages).filter(|reads| *reads >= FANOUT_SWEEP_THRESHOLD)
}

/// The nudge: the read count that triggered it, and the session's configured
/// cap — the same number `SubAgentManager` enforces, so the note never
/// advertises more children than the pool admits.
#[must_use]
pub fn fanout_reminder_body(reads: usize, subagent_cap: usize) -> String {
    format!(
        "## Sub-Agent Fan-Out\n\n\
         You have made {reads} read-only calls of your own in this turn. Up to \
         {subagent_cap} sub-agents can run at once here. If the remaining work has \
         independent pieces, split it now: one child per area or per leaf task, and \
         every `agent_open` in ONE message — opening them one per turn serializes the \
         fan-out. Reading files to understand them is the children's job — ask an \
         `explore` child for the signatures and snippets you need; your own batch of \
         reads can be cleared for context economy before you see it, and a child \
         opened for one area does not cover the files you keep reading for another. \
         Keep a single small read, or a step that needs another step's output, local."
    )
}

/// Build the `<codesmith:runtime_event kind="subagent_fanout">` user message.
/// Role is `"user"` for the same chat-template reason as the plan reminder.
#[must_use]
pub fn fanout_reminder_runtime_message(reads: usize, subagent_cap: usize) -> Message {
    Message {
        role: "user".to_string(),
        content: vec![ContentBlock::Text {
            text: runtime_event_frame(
                RuntimeEventKind::SubagentFanout,
                &format!("\n\n{}", fanout_reminder_body(reads, subagent_cap)),
            ),
            cache_control: None,
        }],
    }
}

/// Push the fan-out nudge when one is owed. No-op outside Agent/Yolo, under
/// the plan contract, or in a turn that was already nudged — once per turn is
/// the whole cadence. `subagent_cap` follows
/// [`note_plan_reminder`]'s contract, except the caller has already settled
/// the `agent_open` filter (a nudge always needs the tool).
pub(crate) fn note_fanout_reminder(
    history: &mut dyn ChatHistory,
    mode: AppMode,
    plan_active: bool,
    subagent_cap: usize,
) {
    if let Some(reads) = fanout_nudge_owed(&history.messages(), mode, plan_active) {
        history.push(fanout_reminder_runtime_message(reads, subagent_cap));
    }
}

/// Decide which reminder (if any) the transcript owes for this step.
///
/// `plan_active` is the live model-initiated plan session
/// (`plan_mode_state.active`); `mode` is the user-selected mode. Either
/// being "plan" puts the session under the contract — the two axes the
/// execution gate also ORs.
#[must_use]
pub fn plan_reminder_due(
    messages: &[Message],
    mode: AppMode,
    plan_active: bool,
) -> Option<PlanReminder> {
    let family = scan_family(messages);
    if mode != AppMode::Plan && !plan_active {
        // Leaving plan: one exit note, once — only when plan mode was
        // announced in this transcript, and only while the plan reminder is
        // still the newest member of the family.
        let exit_owed = match (family.last_plan, family.last_exit) {
            (Some(plan), Some(exit)) => exit < plan,
            (Some(_), None) => true,
            (None, _) => false,
        };
        return exit_owed.then_some(PlanReminder::Exited);
    }
    // Re-entering plan after an exit note binds again: otherwise the newest
    // member of the family stays "you can now make edits" for a whole cadence
    // window, and plan.md tells the model to follow the newest reminder.
    let reentered =
        matches!((family.last_plan, family.last_exit), (Some(plan), Some(exit)) if exit > plan);
    let Some(last_plan) = family.last_plan.filter(|_| !reentered) else {
        // Entering plan (either route): bind immediately.
        return Some(PlanReminder::Full);
    };
    if real_user_turns(messages, last_plan + 1) < TURNS_BETWEEN_PLAN_REMINDERS {
        return None;
    }
    let next = family.plan_count + 1;
    Some(if (next - 1).is_multiple_of(FULL_EVERY_N_PLAN_REMINDERS) {
        PlanReminder::Full
    } else {
        PlanReminder::Sparse
    })
}

/// Where the plan-reminder family sits in the transcript.
#[derive(Debug, Default)]
struct FamilyScan {
    plan_count: u32,
    /// Index of the newest `plan_mode` reminder.
    last_plan: Option<usize>,
    /// Index of the newest `plan_mode_exit` note.
    last_exit: Option<usize>,
}

fn scan_family(messages: &[Message]) -> FamilyScan {
    let mut scan = FamilyScan::default();
    for (index, message) in messages.iter().enumerate() {
        let Some(text) = first_text(message) else {
            continue;
        };
        // `kind="plan_mode"` cannot match the exit kind: after `plan_mode`
        // the exit tag carries `_exit`, not the closing quote.
        if text.contains(&format!("kind=\"{PLAN_EXIT_REMINDER_KIND}\"")) {
            scan.last_exit = Some(index);
        } else if text.contains(&format!("kind=\"{PLAN_REMINDER_KIND}\"")) {
            scan.plan_count = scan.plan_count.saturating_add(1);
            scan.last_plan = Some(index);
        }
    }
    scan
}

/// Count the real user turns in `messages[from..]` — see
/// [`is_real_user_turn`].
fn real_user_turns(messages: &[Message], from: usize) -> usize {
    messages
        .get(from..)
        .unwrap_or_default()
        .iter()
        .filter(|message| is_real_user_turn(message))
        .count()
}

/// Whether a message is a turn the *user* took.
///
/// The transcript has no provenance flag, so this classifies by shape:
/// user-role, carrying text, not a tool result, and not an engine note.
/// Engine notes are recognized two ways — the `runtime_event` prefix, and a
/// leading XML block (`<turn_meta>`/`<diagnostics>` style), which is how
/// the LSP flush arrives. A user message whose own text begins with `>`
/// after a `<turn_meta>` wrapper still counts (that is the normal
/// user-text-message shape).
fn is_real_user_turn(message: &Message) -> bool {
    if message.role != "user" {
        return false;
    }
    if message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
    {
        return false;
    }
    let Some(text) = first_text(message) else {
        return false;
    };
    let text = text.trim_start();
    if text.starts_with(RUNTIME_EVENT_PREFIX) {
        return false;
    }
    let remainder = strip_turn_meta(text).trim_start();
    // The production wrapper is two Text blocks — `<turn_meta>…</turn_meta>`
    // then the note (`user_text_message_with_turn_metadata`): an empty
    // remainder means the payload sits in the next block; classify on that.
    let payload = if remainder.is_empty() {
        message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.trim_start()),
                _ => None,
            })
            .nth(1)
            .unwrap_or("")
    } else {
        remainder
    };
    !payload.starts_with('<')
}

/// Strip one leading `<turn_meta>…</turn_meta>` block, when present.
fn strip_turn_meta(text: &str) -> &str {
    text.strip_prefix("<turn_meta>")
        .and_then(|rest| rest.split_once("</turn_meta>"))
        .map_or(text, |(_, after)| after)
}

fn first_text(message: &Message) -> Option<&str> {
    message.content.iter().find_map(|block| match block {
        ContentBlock::Text { text, .. } => Some(text.as_str()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Message {
        Message {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
        }
    }

    /// The shape a real user message takes once turn metadata is folded in.
    fn wrapped_user(text: &str) -> Message {
        user(&format!("<turn_meta>\nmode: plan\n</turn_meta>\n{text}"))
    }

    fn assistant() -> Message {
        Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::Text {
                text: "working".to_string(),
                cache_control: None,
            }],
        }
    }

    fn tool_result() -> Message {
        Message {
            role: "user".to_string(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "t1".to_string(),
                content: "ok".to_string(),
                is_error: None,
                content_blocks: None,
            }],
        }
    }

    /// An assistant message that made several tool calls at once — the batch
    /// shape the field failure arrived in.
    fn tool_calls(names: &[&str]) -> Message {
        Message {
            role: "assistant".to_string(),
            content: names
                .iter()
                .map(|name| ContentBlock::ToolUse {
                    id: format!("call-{name}"),
                    name: (*name).to_string(),
                    input: serde_json::json!({}),
                    caller: None,
                })
                .collect(),
        }
    }

    /// An assistant message that made one tool call — the shape the fan-out
    /// nudge reads.
    fn tool_call(name: &str) -> Message {
        Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::ToolUse {
                id: format!("call-{}", name),
                name: name.to_string(),
                input: serde_json::json!({}),
                caller: None,
            }],
        }
    }

    /// A turn that opened with `prompt` and then made `count` calls of
    /// `tool`, with each call's result after it.
    fn sweep(prompt: &str, tool: &str, count: usize) -> Vec<Message> {
        let mut turn = vec![user(prompt)];
        for _ in 0..count {
            turn.push(tool_call(tool));
            turn.push(tool_result());
        }
        turn
    }

    /// The production shape: `user_text_message_with_turn_metadata` emits
    /// the wrapper and the note as two Text blocks, not one merged string.
    fn lsp_note() -> Message {
        Message {
            role: "user".to_string(),
            content: vec![
                ContentBlock::Text {
                    text: "<turn_meta>\nprobe\n</turn_meta>".to_string(),
                    cache_control: None,
                },
                ContentBlock::Text {
                    text: "<diagnostics file=\"foo.rs\">\nboom\n</diagnostics>".to_string(),
                    cache_control: None,
                },
            ],
        }
    }

    /// The cap a plan turn advertises in these tests — a stand-in for the
    /// session's configured `max_subagents` (preset `full` uses 32).
    const TEST_CAP: usize = 10;

    fn texts(reminder: PlanReminder, subagent_cap: Option<usize>) -> String {
        let message = plan_reminder_runtime_message(reminder, subagent_cap);
        assert_eq!(message.role, "user", "notes ride the user role");
        match first_text(&message) {
            Some(text) => text.to_string(),
            None => panic!("expected a text block"),
        }
    }

    #[test]
    fn message_shape_is_a_runtime_event() {
        let text = texts(PlanReminder::Full, Some(TEST_CAP));
        assert!(text.starts_with(RUNTIME_EVENT_PREFIX));
        assert!(text.contains("kind=\"plan_mode\""));
        assert!(text.contains("visibility=\"internal\""));
        assert!(text.ends_with("</codesmith:runtime_event>"));
        // The binding half the whole mechanism exists for: the four-phase
        // frame, Phase 1's fan-out mandate at the configured budget, and the
        // solo-work exemption that keeps the mandate honest.
        assert!(text.contains("### Phase 1: Initial Understanding"));
        assert!(text.contains("### Phase 4: Present the plan"));
        assert!(text.contains("Critical: in this phase you should only use the `explore`"));
        assert!(text.contains("up to 10 `explore` agents IN PARALLEL"));
        assert!(text.contains("usually 1 is enough"));
        assert!(text.contains("do not fan it out"));
        assert!(text.contains("the plan is rendered for review"));
        assert!(text.contains("Never ask \"is this plan okay?\""));
    }

    /// The evidence the nudge exists for: a turn reading serially, past the
    /// threshold, is owed one; a shorter sweep is not.
    #[test]
    fn fanout_nudge_is_owed_for_a_serial_read_only_sweep() {
        let short = sweep("map the repo", "read_file", FANOUT_SWEEP_THRESHOLD - 1);
        assert_eq!(fanout_nudge_owed(&short, AppMode::Agent, false), None);

        let long = sweep("map the repo", "read_file", FANOUT_SWEEP_THRESHOLD);
        assert_eq!(
            fanout_nudge_owed(&long, AppMode::Agent, false),
            Some(FANOUT_SWEEP_THRESHOLD)
        );
        assert_eq!(
            fanout_nudge_owed(&long, AppMode::Yolo, false),
            Some(FANOUT_SWEEP_THRESHOLD)
        );
    }

    /// Where something else already mandates delegation, or the turn already
    /// delegated, or a new user message started a fresh window, no nudge.
    #[test]
    fn fanout_nudge_stays_silent_where_it_does_not_apply() {
        let turn = sweep("map the repo", "grep_files", FANOUT_SWEEP_THRESHOLD);
        // The plan contract carries its own fan-out mandate.
        assert_eq!(fanout_nudge_owed(&turn, AppMode::Plan, false), None);
        assert_eq!(fanout_nudge_owed(&turn, AppMode::Agent, true), None);
        // The Router delegates by design.
        assert_eq!(fanout_nudge_owed(&turn, AppMode::Coordinator, false), None);

        // A shell call is not a sweep.
        let shell = sweep("ship it", "exec_shell", FANOUT_SWEEP_THRESHOLD);
        assert_eq!(fanout_nudge_owed(&shell, AppMode::Agent, false), None);

        // A turn that delegated and is not sweeping on its own is left alone.
        let mut delegated = sweep("map the repo", "read_file", FANOUT_SWEEP_THRESHOLD - 1);
        delegated.push(tool_call(AGENT_OPEN_TOOL_NAME));
        assert_eq!(fanout_nudge_owed(&delegated, AppMode::Agent, false), None);

        // A new user message starts a fresh window.
        let mut next = sweep("map the repo", "read_file", FANOUT_SWEEP_THRESHOLD);
        next.push(wrapped_user("and now the tests"));
        assert_eq!(fanout_nudge_owed(&next, AppMode::Agent, false), None);
    }

    /// The field failure the spawn exemption missed (thr_640a6a6e): one child
    /// for an area, and in the same message the parent's own batch of reads
    /// for the rest — swept before the model saw any of it, with no nudge
    /// because the spawn had retired the window. A spawn no longer retires it.
    #[test]
    fn fanout_nudge_is_owed_for_a_hybrid_turn() {
        let mut turn = vec![user("work the plan")];
        turn.push(tool_calls(&["grep_files", "list_dir"]));
        turn.push(tool_result());
        turn.push(tool_calls(&[
            AGENT_OPEN_TOOL_NAME,
            "read_file",
            "read_file",
            "read_file",
            "grep_files",
            "grep_files",
        ]));
        turn.push(tool_result());
        assert_eq!(
            fanout_nudge_owed(&turn, AppMode::Yolo, false),
            Some(2 + 5),
            "a child for one area does not retire the parent's own sweep"
        );
    }

    /// The nudge is a durable runtime event carrying the read count and the
    /// configured cap, and it lands once: its own presence retires the turn.
    #[test]
    fn fanout_nudge_lands_once_as_a_runtime_event() {
        let mut history = codesmith_agent::memory::VecChatHistory::new();
        for message in sweep("map the repo", "read_file", FANOUT_SWEEP_THRESHOLD) {
            history.push(message);
        }
        note_fanout_reminder(&mut history, AppMode::Agent, false, 32);
        note_fanout_reminder(&mut history, AppMode::Agent, false, 32);

        let messages = history.messages();
        let nudges: Vec<_> = messages
            .iter()
            .filter(|message| {
                first_text(message).is_some_and(|text| text.contains("subagent_fanout"))
            })
            .collect();
        assert_eq!(nudges.len(), 1, "one nudge per turn");
        let text = first_text(nudges[0]).expect("text block");
        assert!(text.starts_with(RUNTIME_EVENT_PREFIX));
        assert!(text.contains(&format!("kind=\"{FANOUT_REMINDER_KIND}\"")));
        assert!(text.contains("6 read-only calls of your own in this turn"));
        assert!(text.contains("does not cover the files you keep reading"));
        assert!(text.contains("Up to 32 sub-agents can run at once"));
        assert!(text.ends_with("</codesmith:runtime_event>"));
    }

    /// Without `agent_open` in the turn's request surface the mandate would
    /// name a tool the model cannot call — Phase 1 drops it, the frame stays.
    #[test]
    fn full_without_a_subagent_surface_omits_the_fan_out_mandate() {
        let text = texts(PlanReminder::Full, None);
        assert!(text.contains("### Phase 1: Initial Understanding"));
        assert!(
            !text.contains(AGENT_OPEN_TOOL_NAME),
            "the note must not name a tool the request does not carry"
        );
        assert!(
            !text.contains("`explore`"),
            "no sub-agent type either — there are no sub-agents to type"
        );
        assert!(text.contains("The codebase sweep is your own work here"));
        assert!(text.contains("### Phase 4: Present the plan"));
        assert!(text.contains("Never ask \"is this plan okay?\""));
    }

    #[test]
    fn sparse_and_exit_shape() {
        let sparse = texts(PlanReminder::Sparse, Some(TEST_CAP));
        assert!(sparse.contains("kind=\"plan_mode\""));
        assert!(sparse.contains("Plan mode still active"));
        assert!(sparse.contains("Follow the 4-phase workflow"));
        assert!(sparse.contains("up to 10 read-only `explore` sub-agent sessions"));

        let sparse_without_agents = texts(PlanReminder::Sparse, None);
        assert!(sparse_without_agents.contains("Follow the 4-phase workflow"));
        assert!(!sparse_without_agents.contains(AGENT_OPEN_TOOL_NAME));
        assert!(!sparse_without_agents.contains("`explore`"));

        let exit = texts(PlanReminder::Exited, None);
        assert!(exit.contains("kind=\"plan_mode_exit\""));
        assert!(exit.contains("You can now make edits"));
    }

    #[test]
    fn full_on_entry_then_cadence_rotates_full_and_sparse() {
        // Entry: nothing in the transcript yet.
        assert_eq!(
            plan_reminder_due(&[], AppMode::Plan, false),
            Some(PlanReminder::Full)
        );

        let mut transcript = vec![user("investigate")];
        let mut reminders = Vec::new();
        // 26 turns carries the cadence past a second full reminder (#6).
        for turn in 1..=26 {
            let due = plan_reminder_due(&transcript, AppMode::Plan, false);
            if let Some(reminder) = due {
                reminders.push((turn, reminder));
                transcript.push(plan_reminder_runtime_message(reminder, Some(TEST_CAP)));
            }
            transcript.push(wrapped_user("keep going"));
            transcript.push(assistant());
        }
        // Full at #1 and #6; sparse in the four-turn gaps between them.
        assert_eq!(
            reminders,
            vec![
                (1, PlanReminder::Full),
                (6, PlanReminder::Sparse),
                (11, PlanReminder::Sparse),
                (16, PlanReminder::Sparse),
                (21, PlanReminder::Sparse),
                (26, PlanReminder::Full),
            ]
        );
    }

    #[test]
    fn runtime_notes_and_tool_results_are_not_user_turns() {
        let transcript = vec![
            plan_reminder_runtime_message(PlanReminder::Full, Some(TEST_CAP)),
            lsp_note(),
            tool_result(),
            tool_result(),
            assistant(),
        ];
        // Zero real turns since the reminder — inside the window either way.
        assert_eq!(real_user_turns(&transcript, 1), 0);
        assert_eq!(plan_reminder_due(&transcript, AppMode::Plan, false), None);
    }

    #[test]
    fn agent_mode_does_not_remind_and_exit_fires_once() {
        let mut transcript = vec![
            user("plan this"),
            plan_reminder_runtime_message(PlanReminder::Full, Some(TEST_CAP)),
            wrapped_user("approved"),
        ];
        // Left plan mode with the plan reminder newest in the family → the
        // one-shot exit note.
        assert_eq!(
            plan_reminder_due(&transcript, AppMode::Agent, false),
            Some(PlanReminder::Exited)
        );
        transcript.push(plan_reminder_runtime_message(PlanReminder::Exited, None));
        assert_eq!(plan_reminder_due(&transcript, AppMode::Agent, false), None);

        // Never announced → never noted.
        assert_eq!(
            plan_reminder_due(&[user("hello")], AppMode::Agent, false),
            None
        );
    }

    /// Re-entering plan mode binds again: after the exit note ("you can now
    /// make edits") a plan turn must not run on that note as the newest member
    /// of the family, cadence window or not.
    #[test]
    fn reentering_plan_binds_again_after_the_exit_note() {
        let transcript = vec![
            user("plan this"),
            plan_reminder_runtime_message(PlanReminder::Full, Some(TEST_CAP)),
            wrapped_user("approved"),
            plan_reminder_runtime_message(PlanReminder::Exited, None),
            wrapped_user("back to planning"),
        ];
        assert_eq!(
            plan_reminder_due(&transcript, AppMode::Plan, false),
            Some(PlanReminder::Full)
        );
    }

    #[test]
    fn live_plan_session_reminds_within_an_agent_turn() {
        // A model-initiated session (`enter_plan_mode`) flips the live flag
        // mid-turn; the mode itself is still Agent.
        assert_eq!(
            plan_reminder_due(&[user("go")], AppMode::Agent, true),
            Some(PlanReminder::Full)
        );
    }

    #[test]
    fn turn_classifier_pins_every_shape() {
        assert!(is_real_user_turn(&user("hello")));
        assert!(is_real_user_turn(&wrapped_user("hello")));
        assert!(!is_real_user_turn(&assistant()));
        assert!(!is_real_user_turn(&tool_result()));
        assert!(!is_real_user_turn(&lsp_note()));
        assert!(!is_real_user_turn(&plan_reminder_runtime_message(
            PlanReminder::Sparse,
            None
        )));
    }
}
