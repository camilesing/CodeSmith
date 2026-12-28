//! Micro-compaction: lightweight tool-result clearing without API calls.
//!
//! Clears content from old tool results (file reads, shell output, grep, etc.)
//! while preserving message structure. Triggered by time gaps (>=60 min since
//! last assistant message) or byte thresholds. Not triggered in subagents.
//!
//! What a pass never clears (ZCode's keep-recent posture): the live round —
//! results the model has not answered yet — and the `keep_recent_rounds`
//! most recent completed rounds ([`protect_from`]). Clearing the live round
//! showed the model "[tool result cleared]" for reads it had just made, and
//! it routed its reads through sub-agents (which never micro-compact) to
//! dodge the sweep (thr_b0b8a77d: 53 cleared results, 8 children).

use std::time::Instant;

use crate::models::{ContentBlock, Message};

// Tool names whose results can be micro-compacted (content cleared).
// The knobs below moved to the scriptable policy seam in 0.11.0 (builtin
// `compact-policy` mod → `register_policy("compact-policy", #{...})`,
// pre-0.11.0 values as compiled fallbacks). The engine (what to keep,
// ordering, retries) stays here.

/// Compiled fallback for the compactable-tool list (see `policy_read`).
/// The canonical registered names come first; the legacy spellings
/// (`file_read`/`grep`/`glob`/`web_fetch`) stay so a resumed pre-rename
/// transcript — whose tool_use blocks carry the old names — still sweeps.
const DEFAULT_MICRO_COMPACT_TOOL_NAMES: &[&str] = &[
    "read_file",
    "grep_files",
    "file_search",
    "fetch_url",
    "exec_shell",
    "exec_shell_wait",
    "exec_shell_interact",
    "web_search",
    "write_file",
    "apply_patch",
    "edit_file",
    "file_read",
    "grep",
    "glob",
    "web_fetch",
];

/// Compiled fallback for the placeholder text.
pub const DEFAULT_CLEARED_PLACEHOLDER: &str = "[tool result cleared for context economy]";
/// A drift placeholder the pass tests simulate
/// (`trigger_does_not_latch_after_a_pass_and_drift_does_not_reclear`): no
/// released version wrote it — the sweep has cleared to
/// [`DEFAULT_CLEARED_PLACEHOLDER`] (or the policy's text) since the first
/// commit — but a transcript carrying it reads as cleared all the same.
const EARLIER_CLEARED_PLACEHOLDER: &str =
    "[result cleared by an earlier CodeSmith version; re-run the tool to see it again]";
/// Compiled fallback for the time trigger (60-minute threshold).
const DEFAULT_TIME_TRIGGER_GAP_SECS: u64 = 3600;
/// Compiled fallback for the keep-recent window (ZCode's
/// `DEFAULT_MICROCOMPACT_KEEP_RECENT_TOOL_RESULTS`): the most recent
/// completed rounds a pass leaves intact on top of the live round.
pub const DEFAULT_KEEP_RECENT_ROUNDS: usize = 5;

/// The effective compact-policy knobs (published policy → compiled
/// fallbacks). Cached per call — callers read fields directly.
pub(crate) fn policy_read() -> CompactPolicyKnobs {
    CompactPolicyKnobs {
        cache_trigger_threshold: codesmith_agent::policy::policy_usize(
            codesmith_agent::policy::PolicyKind::CompactPolicy,
            "cache_trigger_threshold",
            32 * 1024,
            10 * 1024 * 1024,
        ),
        time_trigger_gap_secs: codesmith_agent::policy::policy_usize(
            codesmith_agent::policy::PolicyKind::CompactPolicy,
            "time_trigger_gap_secs",
            DEFAULT_TIME_TRIGGER_GAP_SECS as usize,
            30 * 24 * 3600,
        ) as u64,
        micro_compactable_tools: codesmith_agent::policy::policy_string_list(
            codesmith_agent::policy::PolicyKind::CompactPolicy,
            "micro_compactable_tools",
            DEFAULT_MICRO_COMPACT_TOOL_NAMES,
            64,
        ),
        cleared_placeholder: codesmith_agent::policy::policy_string(
            codesmith_agent::policy::PolicyKind::CompactPolicy,
            "cleared_placeholder",
            DEFAULT_CLEARED_PLACEHOLDER,
            512,
        ),
        keep_head_chars: codesmith_agent::policy::policy_usize(
            codesmith_agent::policy::PolicyKind::CompactPolicy,
            "keep_head_chars",
            0,
            64 * 1024,
        ),
        keep_tail_chars: codesmith_agent::policy::policy_usize(
            codesmith_agent::policy::PolicyKind::CompactPolicy,
            "keep_tail_chars",
            0,
            64 * 1024,
        ),
        keep_recent_rounds: codesmith_agent::policy::policy_usize(
            codesmith_agent::policy::PolicyKind::CompactPolicy,
            "keep_recent_rounds",
            DEFAULT_KEEP_RECENT_ROUNDS,
            64,
        ),
    }
}

/// The compact-policy knobs (see `policy_read`).
pub(crate) struct CompactPolicyKnobs {
    pub cache_trigger_threshold: usize,
    pub time_trigger_gap_secs: u64,
    pub micro_compactable_tools: Vec<String>,
    pub cleared_placeholder: String,
    /// dsh-style partial clear (decision point 3, "sweep before move"):
    /// when > 0, a cleared result keeps its head/tail around the
    /// placeholder instead of collapsing to the placeholder alone —
    /// errors live at the tail of a shell log, hits at the head of a
    /// search. `0` (the default) keeps the bare-placeholder behavior.
    /// These parameterize the compiled builtin sweep rule; script rules
    /// (`register_sweep_rule`) carry their own replacement parameters.
    pub keep_head_chars: usize,
    pub keep_tail_chars: usize,
    /// The keep-recent window's width: completed rounds (an assistant
    /// tool-use message plus the results answering it) a cadence pass never
    /// clears, newest first, on top of the always-kept live round. The
    /// engine owns the window ([`protect_from`]); this knob is its width.
    pub keep_recent_rounds: usize,
}

/// Per-session micro-compaction state.
#[derive(Debug, Clone)]
pub struct MicroCompactState {
    /// Timestamp of the last assistant message in the session.
    /// Used for time-based trigger (>=60 min gap).
    pub last_assistant_message_at: Option<Instant>,
    /// Bytes cleared by the most recent micro-compaction pass. Reset at the
    /// end of every pass — the old never-reset accumulator crossed the
    /// trigger threshold once and latched it for the session's lifetime,
    /// re-triggering compaction on every turn with nothing left to clear.
    pub bytes_cleared: usize,
    /// Byte threshold for cache-trigger micro-compaction.
    pub cache_trigger_threshold: usize,
    /// tool_use_ids already cleared by a previous pass. Cleared-ness is
    /// tracked by identity, not by comparing against the current
    /// placeholder text: the placeholder is policy-controlled and can
    /// change between passes, and string comparison under placeholder
    /// drift re-cleared (and double-counted) already-cleared results.
    pub cleared_tool_ids: std::collections::HashSet<String>,
}

impl Default for MicroCompactState {
    fn default() -> Self {
        Self {
            last_assistant_message_at: None,
            bytes_cleared: 0,
            // Policy-seeded default (builtin compact-policy mod; the
            // compiled fallback matches — see policy_read).
            cache_trigger_threshold: policy_read().cache_trigger_threshold,
            cleared_tool_ids: std::collections::HashSet::new(),
        }
    }
}

/// Check whether a tool name is micro-compactable.
pub fn is_micro_compactable_tool(name: &str) -> bool {
    policy_read()
        .micro_compactable_tools
        .iter()
        .any(|t| t == name)
}

/// Whether a stored tool result's content is a micro-compaction placeholder —
/// the published policy's text, the compiled default, or an earlier version's
/// — rather than the tool's own output. `keep_head_chars`/`keep_tail_chars`
/// wrap the placeholder in kept head/tail text, so the match looks inside the
/// content.
pub fn is_cleared_tool_result(content: &str) -> bool {
    let policy_placeholder = policy_read().cleared_placeholder;
    [
        policy_placeholder.as_str(),
        DEFAULT_CLEARED_PLACEHOLDER,
        EARLIER_CLEARED_PLACEHOLDER,
    ]
    .into_iter()
    .any(|placeholder| !placeholder.is_empty() && content.contains(placeholder))
}

// === sweep rules: the "sweep before move" dispatch =========================
//
// WHICH old results a pass may clear is compiled code, not a host branch:
// a mod's `register_sweep_rule` closures (load-time compiled, resolved via
// `ExtensionRunner::sweep_rules`) come first in load order, and the
// compiled builtin rule rides last as the fallback. The host owns only the
// clearing primitive below (replacement execution, byte accounting,
// idempotence, pairing) and the time/byte trigger cadence. Loading a rule
// IS the behavior switch — no config knob gates it in Rust.

/// The host-built view a sweep rule's `eligible` closure sees — pure data,
/// token/char counts precomputed, `content_head` capped so a script never
/// touches a full payload.
pub struct SweepView<'a> {
    pub tool: &'a str,
    pub is_error: bool,
    pub has_media: bool,
    pub content_chars: usize,
    /// Lowercased head of the content (≤ 512 chars) — enough for an
    /// eligibility judgment (error-marker scans), never the whole body.
    pub content_head_lower: String,
    /// Inside the live round (at/after the last assistant message)?
    pub in_live_round: bool,
}

impl SweepView<'_> {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "tool": self.tool,
            "is_error": self.is_error,
            "has_media": self.has_media,
            "content_chars": self.content_chars,
            "content_head": self.content_head_lower,
            "in_live_round": self.in_live_round,
        })
    }
}

/// One resolved sweep rule — an eligibility callable (compiled builtin
/// predicate or a load-time-compiled script closure) plus its replacement
/// parameters.
pub struct ResolvedSweepRule {
    /// Observability label ("builtin" or `<mod>/<rule>`).
    pub label: String,
    eligible: Box<dyn Fn(&SweepView) -> bool + Send + Sync>,
    pub placeholder: String,
    pub keep_head_chars: usize,
    pub keep_tail_chars: usize,
}

impl ResolvedSweepRule {
    #[must_use]
    pub fn eligible(&self, view: &SweepView) -> bool {
        (self.eligible)(view)
    }
}

/// The compiled builtin rule: eligibility is the compactable-tool list
/// (policy-owned), replacement parameters the compact-policy knobs.
fn compiled_builtin_rule() -> ResolvedSweepRule {
    let knobs = policy_read();
    ResolvedSweepRule {
        label: "builtin".to_string(),
        // Errors and media results are never cleared (ZCode's
        // `clearErrorResults = false` and media guard): a failure line is
        // what the next turn reasons from, and an image cannot be re-read
        // from a placeholder.
        eligible: Box::new(|view| {
            is_micro_compactable_tool(view.tool) && !view.is_error && !view.has_media
        }),
        placeholder: knobs.cleared_placeholder,
        keep_head_chars: knobs.keep_head_chars,
        keep_tail_chars: knobs.keep_tail_chars,
    }
}

/// The rule set a micro-compaction pass runs against — the single
/// dispatch surface. Script rules (in load order) claim first; the
/// compiled builtin rule always answers last, so behavior without mods is
/// byte-for-byte the pre-seam pass.
///
/// A pass fired only by a script rule's presence must run
/// [`SweepRules::without_builtin`]. What no rule may clear — the live round
/// and the `keep_recent_rounds` most recent completed rounds — is decided
/// before dispatch ([`protect_from`]): engine policy, binding on scripts.
pub struct SweepRules {
    script_rules: Vec<ResolvedSweepRule>,
    builtin_rule: ResolvedSweepRule,
    /// Whether the builtin rule answers last in this pass's dispatch.
    builtin_participates: bool,
    /// Completed rounds a pass leaves intact, newest first (the live round
    /// is always intact). Seeded from the `compact-policy` knob; an
    /// overflow-recovery pass narrows it to 0 ([`Self::keeping_recent_rounds`])
    /// since the cascade's next steps are dearer than old results.
    keep_recent_rounds: usize,
}

impl Default for SweepRules {
    fn default() -> Self {
        Self::compiled()
    }
}

impl SweepRules {
    /// Resolve from the loaded mods (their compiled `eligible` closures)
    /// plus the compiled builtin fallback. Constructed per pass, so a
    /// `/mods reload` takes effect on the next pass.
    #[must_use]
    pub fn from_runner(
        runner: Option<&std::sync::Arc<codesmith_extensions::ExtensionRunner>>,
    ) -> Self {
        let script_rules = runner
            .map(|r| r.sweep_rules())
            .unwrap_or_default()
            .into_iter()
            .map(|rule| {
                let label = format!("{}/{}", rule.mod_id, rule.name);
                let name = rule.name.clone();
                let placeholder = rule.placeholder.clone();
                let keep_head_chars = rule.keep_head_chars;
                let keep_tail_chars = rule.keep_tail_chars;
                ResolvedSweepRule {
                    label,
                    eligible: Box::new(move |view: &SweepView| {
                        rule.eligible(&view.to_json()).unwrap_or_else(|err| {
                            tracing::error!(
                                target: "compaction",
                                "sweep rule {name:?} eligible failed: {err} — treating as not-eligible"
                            );
                            false
                        })
                    }),
                    placeholder,
                    keep_head_chars,
                    keep_tail_chars,
                }
            })
            .collect();
        Self {
            script_rules,
            builtin_rule: compiled_builtin_rule(),
            builtin_participates: true,
            keep_recent_rounds: policy_read().keep_recent_rounds,
        }
    }

    /// No mod system (embeds/tests): the compiled builtin rule alone.
    #[must_use]
    pub fn compiled() -> Self {
        Self {
            script_rules: Vec::new(),
            builtin_rule: compiled_builtin_rule(),
            builtin_participates: true,
            keep_recent_rounds: policy_read().keep_recent_rounds,
        }
    }

    /// Narrow the keep window. An overflow-recovery pass runs with `0` —
    /// every completed round clearable, the live round still not.
    #[must_use]
    pub fn keeping_recent_rounds(mut self, rounds: usize) -> Self {
        self.keep_recent_rounds = rounds;
        self
    }

    /// The dispatch for a pass fired by a script rule's presence alone:
    /// script rules only. The builtin rule keeps its own time/byte cadence
    /// ([`builtin_cadence_due`]) — riding a presence-fired pass it would
    /// clear every compactable result past the keep window on each step a
    /// script rule has a claim.
    #[must_use]
    pub fn without_builtin(mut self) -> Self {
        self.builtin_participates = false;
        self
    }

    /// First-match dispatch: script rules in load order, then the
    /// compiled builtin rule (when it participates in this pass). `None`
    /// = nobody claims (leave intact).
    fn first_claim(&self, view: &SweepView) -> Option<&ResolvedSweepRule> {
        self.first_script_claim(view).or_else(|| {
            (self.builtin_participates && self.builtin_rule.eligible(view))
                .then_some(&self.builtin_rule)
        })
    }

    /// The script rules' half of the dispatch (load order, first match).
    fn first_script_claim(&self, view: &SweepView) -> Option<&ResolvedSweepRule> {
        self.script_rules.iter().find(|rule| rule.eligible(view))
    }

    /// The script-rule trigger: some loaded rule would clear a result in a
    /// COMPLETED round. This is how "load a rule" changes the pass's
    /// cadence too (omp's elision fires on presence, not on the byte
    /// threshold) — the builtin rule never participates here; its cadence
    /// stays the time/byte triggers below. It asks the pass's own decision
    /// (`sweep_decision_for`), so an already-cleared id or a result too
    /// small to benefit does not count: the lane re-arms once a pass has
    /// run instead of latching the trigger for the rest of the session.
    fn any_script_rule_claims(&self, messages: &[Message], state: &MicroCompactState) -> bool {
        if self.script_rules.is_empty() {
            return false;
        }
        let tool_use_names = collect_tool_use_names(messages);
        let builtin_placeholder = policy_read().cleared_placeholder;
        let from = protect_from(messages, self.keep_recent_rounds);
        messages
            .iter()
            .take(from)
            .flat_map(|msg| msg.content.iter())
            .any(|block| {
                sweep_decision_for(
                    block,
                    &tool_use_names,
                    false,
                    state,
                    &builtin_placeholder,
                    self,
                    true,
                )
                .is_some()
            })
    }
}

/// Build the [`SweepView`] for one tool-result block (None for
/// non-results / unknown tools).
fn sweep_view_of<'a>(
    block: &'a ContentBlock,
    tool_use_names: &'a std::collections::HashMap<String, String>,
    in_live_round: bool,
) -> Option<SweepView<'a>> {
    let ContentBlock::ToolResult {
        tool_use_id,
        content,
        is_error,
        content_blocks,
        ..
    } = block
    else {
        return None;
    };
    let tool = tool_use_names.get(tool_use_id)?;
    let has_media = content_blocks.as_ref().is_some_and(|b| {
        b.iter()
            .any(|blk| blk.get("type").and_then(|v| v.as_str()) == Some("image"))
    });
    let content_head_lower: String = content
        .chars()
        .take(512)
        .flat_map(char::to_lowercase)
        .collect();
    Some(SweepView {
        tool,
        is_error: *is_error == Some(true),
        has_media,
        content_chars: content.chars().count(),
        content_head_lower,
        in_live_round,
    })
}

/// Determine whether micro-compaction should be triggered.
///
/// Triggers when:
/// 1. Time trigger: >=60 minutes since last assistant message
/// 2. Cache trigger: accumulated bytes_cleared exceeds threshold
/// 3. Enough CLEARABLE bytes — compactable results beyond the keep window
///    ([`protect_from`]) that a rule would claim — OR any loaded sweep rule
///    claims such a result (loading a rule switches the cadence — no host
///    knob gates it).
///
/// Does NOT trigger in subagents (is_subagent=true).
pub fn should_trigger_micro_compact(
    messages: &[Message],
    state: &MicroCompactState,
    is_subagent: bool,
    sweep: &SweepRules,
) -> bool {
    if is_subagent {
        return false;
    }
    builtin_cadence_due(messages, state, sweep) || sweep.any_script_rule_claims(messages, state)
}

/// Whether the time trigger fires: at least `gap_secs` since the last
/// assistant message, and only when one was recorded. A pure function so
/// the trigger is testable on a host whose monotonic clock is younger than
/// the gap (every per-job CI runner). Known limitation: no production code
/// records `last_assistant_message_at` yet, so the lane never fires there.
fn time_gap_due(last_at: Option<Instant>, now: Instant, gap_secs: u64) -> bool {
    last_at.is_some_and(|last_at| now.duration_since(last_at).as_secs() >= gap_secs)
}

/// The builtin rule's own cadence — the time/byte lanes of
/// [`should_trigger_micro_compact`], without the script-rule presence
/// lane. A pass that fires while this is `false` was fired by a script
/// rule alone and must dispatch [`SweepRules::without_builtin`].
pub fn builtin_cadence_due(
    messages: &[Message],
    state: &MicroCompactState,
    sweep: &SweepRules,
) -> bool {
    // Time trigger: large gap since last assistant message means cache is stale.
    if time_gap_due(
        state.last_assistant_message_at,
        Instant::now(),
        policy_read().time_trigger_gap_secs,
    ) {
        return true;
    }

    // Cache trigger: accumulated tool result bytes exceed threshold.
    if state.bytes_cleared >= state.cache_trigger_threshold {
        return true;
    }

    // Enough clearable bytes to warrant a pass. Measured past the keep
    // window: compactable bytes inside it would trip the trigger on every
    // step for a pass that has nothing to do.
    estimate_clearable_bytes(messages, state, sweep) >= state.cache_trigger_threshold
}

/// The first message index a pass may clear. Everything at or after it is the
/// model's unread or still-fresh input and stays intact, whatever a rule
/// says:
///
/// - the live round: at/after the last assistant message, i.e. results the
///   model has not answered yet;
/// - the `keep_recent_rounds` most recent completed rounds (a round = an
///   assistant message carrying tool-use blocks plus the results answering
///   it), ZCode's `keepRecentToolResults`. Fewer completed rounds than the
///   window protects the whole completed region.
///
/// Engine policy ("what to keep"), so it binds script rules too; a rule's
/// `in_live_round` view field stays for finer decisions on what does reach
/// dispatch.
fn protect_from(messages: &[Message], keep_recent_rounds: usize) -> usize {
    let last_assistant = messages.iter().rposition(|m| m.role == "assistant");
    let live_from = last_assistant.map_or(0, |idx| idx + 1);
    if keep_recent_rounds == 0 {
        return live_from;
    }
    // The last assistant message opens the live round (its results follow
    // it); completed rounds open at earlier assistant tool-use messages.
    let completed_until = last_assistant.unwrap_or(0);
    let mut starts_seen = 0usize;
    for idx in (0..completed_until).rev() {
        let round_start = messages[idx].role == "assistant"
            && messages[idx]
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
        if round_start {
            starts_seen += 1;
            if starts_seen == keep_recent_rounds {
                return idx;
            }
        }
    }
    0
}

/// Estimate the bytes a pass would clear now: for every tool result before
/// [`protect_from`], the same decision the pass makes (already-cleared,
/// too-small, error, media and unclaimed results count zero), summed.
fn estimate_clearable_bytes(
    messages: &[Message],
    state: &MicroCompactState,
    sweep: &SweepRules,
) -> usize {
    let tool_use_names = collect_tool_use_names(messages);
    let builtin_placeholder = policy_read().cleared_placeholder;
    let from = protect_from(messages, sweep.keep_recent_rounds);
    messages
        .iter()
        .take(from)
        .flat_map(|msg| msg.content.iter())
        .filter_map(|block| {
            sweep_decision_for(
                block,
                &tool_use_names,
                false,
                state,
                &builtin_placeholder,
                sweep,
                false,
            )
        })
        .map(|(_, _, saved)| saved)
        .sum()
}

/// Build a map of tool_use_id -> tool_name from messages.
fn collect_tool_use_names(messages: &[Message]) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for msg in messages {
        for block in &msg.content {
            if let ContentBlock::ToolUse { id, name, .. } = block {
                map.insert(id.clone(), name.clone());
            }
        }
    }
    map
}

/// The decide/execute split's decision half: everything a pass needs to
/// know about one candidate, computed under a read-only borrow —
/// `(tool_use_id, replacement, bytes_saved)`. `None` = leave intact.
/// `script_only` asks the script rules alone (the presence trigger's
/// question), whatever the pass's builtin participation.
fn sweep_decision_for(
    block: &ContentBlock,
    tool_use_names: &std::collections::HashMap<String, String>,
    in_live_round: bool,
    state: &MicroCompactState,
    builtin_placeholder: &str,
    sweep: &SweepRules,
    script_only: bool,
) -> Option<(String, String, usize)> {
    let ContentBlock::ToolResult {
        tool_use_id,
        content,
        content_blocks,
        ..
    } = block
    else {
        return None;
    };
    // Identity check (not placeholder-text equality): the placeholder is
    // policy/rule-controlled; drift between passes used to make string
    // comparison re-clear and double-count already-cleared results.
    if state.cleared_tool_ids.contains(tool_use_id) || content == builtin_placeholder {
        return None;
    }
    let view = sweep_view_of(block, tool_use_names, in_live_round)?;
    // Size both payload holders: `content_blocks` can carry the real
    // payload while `content` is a short fallback, and a content-only
    // length skips clearing exactly those results.
    let blocks_len = content_blocks
        .as_ref()
        .and_then(|b| serde_json::to_string(b).ok())
        .map_or(0, |s| s.len());
    let original_len = content.len() + blocks_len;
    // ONE dispatch: the first claiming rule's replacement — the bare
    // placeholder, or (keep_head/keep_tail > 0) a dsh-style
    // head+placeholder+tail slice (errors live at a shell log's tail,
    // hits at a search's head, so the kept ends carry exactly what a
    // later turn re-reads for).
    let rule = if script_only {
        sweep.first_script_claim(&view)
    } else {
        sweep.first_claim(&view)
    }?;
    let replacement = if rule.keep_head_chars > 0 || rule.keep_tail_chars > 0 {
        let head = super::compact::truncate_chars(content, rule.keep_head_chars).to_string();
        let tail = super::compact::tail_chars(content, rule.keep_tail_chars);
        if head.len() + tail.len() >= original_len {
            // Keeping both ends costs more than clearing saves.
            return None;
        }
        format!("{head}\n{}\n{tail}", rule.placeholder)
    } else {
        rule.placeholder.clone()
    };
    if original_len <= replacement.len() {
        return None; // Too small to benefit from clearing
    }
    let saved = original_len.saturating_sub(replacement.len());
    Some((tool_use_id.clone(), replacement, saved))
}

/// Apply micro-compaction to messages.
///
/// ONE dispatch per candidate: the resolved sweep rules (script rules in
/// load order, then the compiled builtin rule) decide eligibility and the
/// replacement parameters; this primitive executes the clear —
/// idempotence, byte accounting, pairing preservation. Preserves message
/// structure and tool_use/tool_result pairs.
///
/// Returns the number of bytes cleared by this pass.
pub fn micro_compact_messages(
    messages: &mut [Message],
    state: &mut MicroCompactState,
    sweep: &SweepRules,
) -> usize {
    let tool_use_names = collect_tool_use_names(messages);
    let builtin_placeholder = policy_read().cleared_placeholder;
    let from = protect_from(messages, sweep.keep_recent_rounds);
    let mut bytes_cleared = 0usize;

    for (msg_idx, msg) in messages.iter_mut().enumerate() {
        if msg_idx >= from {
            break; // the live round and the keep window are never targets
        }
        for block in msg.content.iter_mut() {
            // Decide (read-only borrow), then execute (mutable) — the
            // split keeps the borrow checker and the dispatch honest.
            let Some((tool_use_id, replacement, saved)) = sweep_decision_for(
                block,
                &tool_use_names,
                false,
                state,
                &builtin_placeholder,
                sweep,
                false,
            ) else {
                continue;
            };
            bytes_cleared += saved;
            state.cleared_tool_ids.insert(tool_use_id);
            if let ContentBlock::ToolResult {
                content,
                content_blocks,
                ..
            } = block
            {
                *content = replacement;
                *content_blocks = None;
            }
        }
    }

    state.bytes_cleared = bytes_cleared;
    bytes_cleared
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The policy snapshot is process-global; tests in this module
    /// serialize through this guard (publish/assert/clear as one section).
    fn policy_test_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::policy_test_lock()
    }
    use serde_json::json;

    fn msg(role: &str, text: &str) -> Message {
        Message {
            role: role.to_string(),
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
        }
    }

    fn tool_use_msg(id: &str, name: &str, input: serde_json::Value) -> Message {
        Message {
            role: "assistant".to_string(),
            content: vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: name.to_string(),
                input,
                caller: None,
            }],
        }
    }

    fn tool_result_msg(id: &str, content: &str) -> Message {
        Message {
            role: "user".to_string(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.to_string(),
                content: content.to_string(),
                is_error: None,
                content_blocks: None,
            }],
        }
    }

    /// One COMPLETED round: an assistant tool-use and the result that
    /// answers it.
    fn completed_round(id: &str, tool: &str, result: &str, is_error: Option<bool>) -> Vec<Message> {
        vec![
            tool_use_msg(id, tool, json!({})),
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: id.to_string(),
                    content: result.to_string(),
                    is_error,
                    content_blocks: None,
                }],
            },
        ]
    }

    fn result_at(messages: &[Message], idx: usize) -> String {
        match &messages[idx].content[0] {
            ContentBlock::ToolResult { content, .. } => content.clone(),
            other => panic!("expected tool result at {idx}, got {other:?}"),
        }
    }

    /// Regression (thr_b0b8a77d): the pre-request pass cleared the LIVE
    /// round — results the model had just asked for and not yet answered —
    /// so every fresh read came back "[tool result cleared]" and the model
    /// worked around it by routing reads through sub-agents (which never
    /// micro-compact). The live round is never a target.
    #[test]
    fn live_round_results_are_never_cleared() {
        let _guard = policy_test_lock();
        // Four reads in one live round, 20 KB each: 80 KB of compactable
        // bytes trips the 32 KB byte trigger.
        let mut messages = vec![msg("user", "fix the logo")];
        messages.push(Message {
            role: "assistant".to_string(),
            content: (0..4)
                .map(|i| ContentBlock::ToolUse {
                    id: format!("r{i}"),
                    name: "read_file".to_string(),
                    input: json!({ "path": format!("f{i}") }),
                    caller: None,
                })
                .collect(),
        });
        for i in 0..4 {
            messages.push(tool_result_msg(&format!("r{i}"), &"x".repeat(20 * 1024)));
        }
        let mut state = MicroCompactState::default();
        let sweep = SweepRules::compiled();
        // 80 KB compactable, none of it clearable: the trigger measures what
        // a pass could clear, and a direct pass is a no-op — the live round
        // is the model's unread input.
        assert!(!should_trigger_micro_compact(
            &messages, &state, false, &sweep
        ));

        let cleared = micro_compact_messages(&mut messages, &mut state, &sweep);
        assert_eq!(cleared, 0, "the live round is the model's unread input");
        for i in 0..4 {
            assert_eq!(
                result_at(&messages, 2 + i).len(),
                20 * 1024,
                "read {i} intact"
            );
        }
        assert!(state.cleared_tool_ids.is_empty());
    }

    /// The builtin rule never clears error or media results (ZCode's
    /// `clearErrorResults = false` and media guard): a failure line is what
    /// the next turn reasons from, and an image cannot be re-read from a
    /// placeholder. Seeded six rounds deep so the keep window is no shield —
    /// only the rule's own eligibility stands between them and a clear.
    #[test]
    fn builtin_rule_leaves_error_and_media_results_intact() {
        let _guard = policy_test_lock();
        let failing = format!("error: pattern invalid\n{}", "context ".repeat(2000));
        let mut messages = vec![
            msg("user", "go"),
            tool_use_msg("e1", "exec_shell", json!({ "command": "make" })),
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "e1".to_string(),
                    content: failing.clone(),
                    is_error: Some(true),
                    content_blocks: None,
                }],
            },
            tool_use_msg("m1", "read_file", json!({ "path": "shot.png" })),
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "m1".to_string(),
                    content: "see image".to_string(),
                    is_error: None,
                    content_blocks: Some(vec![json!({
                        "type": "image",
                        "data": "x".repeat(4096),
                    })]),
                }],
            },
        ];
        for i in 0..6 {
            messages.extend(completed_round(
                &format!("s{i}"),
                "grep_files",
                &"hit ".repeat(50),
                None,
            ));
        }
        messages.push(msg("assistant", "done"));

        let mut state = MicroCompactState::default();
        let cleared = micro_compact_messages(&mut messages, &mut state, &SweepRules::compiled());
        // The first small round is beyond the window and still clears — the
        // pass ran; the error and the media result are what it refused.
        assert!(cleared > 0, "an old uneventful round still clears");
        assert_eq!(result_at(&messages, 2), failing, "error result intact");
        let ContentBlock::ToolResult {
            content,
            content_blocks,
            ..
        } = &messages[4].content[0]
        else {
            panic!("expected tool result");
        };
        assert_eq!(content, "see image", "media result intact");
        assert!(content_blocks.is_some(), "media blocks not dropped");
        assert!(!state.cleared_tool_ids.contains("e1"));
        assert!(!state.cleared_tool_ids.contains("m1"));
    }

    /// ZCode's keep window: the `keep_recent_rounds` most recent COMPLETED
    /// rounds stay readable; only rounds older than that clear.
    #[test]
    fn keep_recent_rounds_protects_the_latest_completed_rounds() {
        let _guard = policy_test_lock();
        let mut messages = vec![msg("user", "go")];
        for i in 0..7 {
            messages.extend(completed_round(
                &format!("r{i}"),
                "read_file",
                &"x".repeat(2048),
                None,
            ));
        }
        messages.push(msg("assistant", "done"));

        let mut state = MicroCompactState::default();
        let cleared = micro_compact_messages(
            &mut messages,
            &mut state,
            &SweepRules::compiled().keeping_recent_rounds(2),
        );
        assert!(cleared > 0);
        // user(0), then round i at 1 + 2i (tool_use) and 2 + 2i (result).
        for i in 0..7 {
            let content = result_at(&messages, 2 + 2 * i);
            if i < 5 {
                assert_eq!(
                    content, DEFAULT_CLEARED_PLACEHOLDER,
                    "round {i} is past the window"
                );
            } else {
                assert_eq!(content.len(), 2048, "round {i} is inside the window");
            }
        }
        assert_eq!(state.cleared_tool_ids.len(), 5);
    }

    /// The byte trigger asks what a pass could clear — bytes beyond the keep
    /// window — so compactable bytes that all sit inside the window (or in
    /// the live round) do not trip it step after step for a pass with
    /// nothing to do.
    #[test]
    fn trigger_counts_only_bytes_beyond_the_keep_window() {
        use codesmith_agent::policy::{PolicyKind, clear_published_policies, publish_policies};
        use std::collections::HashMap;
        let _guard = policy_test_lock();
        let mut messages = vec![msg("user", "go")];
        for i in 0..3 {
            messages.extend(completed_round(
                &format!("r{i}"),
                "read_file",
                &"x".repeat(20 * 1024),
                None,
            ));
        }
        messages.push(msg("assistant", "done"));
        // 60 KB compactable, every byte of it inside the default 5-round
        // window — not clearable, so the 32 KB trigger stays quiet.
        let state = MicroCompactState::default();
        let sweep = SweepRules::compiled();
        assert!(!builtin_cadence_due(&messages, &state, &sweep));
        assert!(!should_trigger_micro_compact(
            &messages, &state, false, &sweep
        ));

        // Narrow the window to one round: the two oldest rounds (40 KB) are
        // clearable and the trigger fires.
        let mut set = HashMap::new();
        set.insert(
            PolicyKind::CompactPolicy,
            serde_json::json!({ "keep_recent_rounds": 1 }),
        );
        publish_policies(set);
        let sweep = SweepRules::compiled();
        assert_eq!(sweep.keep_recent_rounds, 1);
        assert!(builtin_cadence_due(&messages, &state, &sweep));
        // A fresh live round on top adds compactable but not clearable bytes:
        // the trigger was already due, and a second live-only transcript
        // is not.
        messages.extend(completed_round(
            "live",
            "read_file",
            &"y".repeat(40 * 1024),
            None,
        ));
        assert_eq!(
            estimate_clearable_bytes(&messages, &state, &sweep),
            2 * (20 * 1024 - DEFAULT_CLEARED_PLACEHOLDER.len()),
            "the live round's 40 KB is not counted"
        );
        clear_published_policies();
    }

    /// An overflow-recovery pass narrows the window to 0 — every completed
    /// round clearable — but the live round is still the model's unread input.
    #[test]
    fn emergency_keep_zero_still_protects_the_live_round() {
        let _guard = policy_test_lock();
        let mut messages = vec![
            msg("user", "go"),
            tool_use_msg("old", "read_file", json!({})),
            tool_result_msg("old", &"x".repeat(40 * 1024)),
            msg("assistant", "seen"),
            tool_use_msg("live", "read_file", json!({})),
            tool_result_msg("live", &"y".repeat(40 * 1024)),
        ];
        let mut state = MicroCompactState::default();
        let cleared = micro_compact_messages(
            &mut messages,
            &mut state,
            &SweepRules::compiled().keeping_recent_rounds(0),
        );
        assert!(cleared > 0);
        assert_eq!(result_at(&messages, 2), DEFAULT_CLEARED_PLACEHOLDER);
        assert_eq!(
            result_at(&messages, 5).len(),
            40 * 1024,
            "live round intact"
        );
        assert_eq!(state.cleared_tool_ids.len(), 1);
    }

    /// The window width is a `compact-policy` knob: compiled default 5, a
    /// published override wins.
    #[test]
    fn keep_recent_rounds_reads_the_published_policy() {
        use codesmith_agent::policy::{PolicyKind, clear_published_policies, publish_policies};
        use std::collections::HashMap;
        let _guard = policy_test_lock();
        assert_eq!(policy_read().keep_recent_rounds, DEFAULT_KEEP_RECENT_ROUNDS);
        assert_eq!(
            SweepRules::compiled().keep_recent_rounds,
            DEFAULT_KEEP_RECENT_ROUNDS
        );
        let mut set = HashMap::new();
        set.insert(
            PolicyKind::CompactPolicy,
            serde_json::json!({ "keep_recent_rounds": 1 }),
        );
        publish_policies(set);
        assert_eq!(SweepRules::compiled().keep_recent_rounds, 1);
        clear_published_policies();
    }

    #[test]
    fn trigger_does_not_latch_after_a_pass_and_drift_does_not_reclear() {
        let _guard = policy_test_lock();
        // One pass clears a big result; the counter reflects only that
        // pass (not a lifetime accumulator), and a placeholder change
        // between passes must not re-clear the already-cleared result.
        let mut messages = vec![
            tool_use_msg("c1", "file_read", json!({"path": "a"})),
            tool_result_msg("c1", &"x".repeat(64 * 1024)),
            msg("assistant", "done"),
        ];
        let mut state = MicroCompactState {
            cache_trigger_threshold: 1024,
            ..MicroCompactState::default()
        };
        let first = micro_compact_messages(
            &mut messages,
            &mut state,
            &SweepRules::compiled().keeping_recent_rounds(0),
        );
        assert!(first > 0);
        assert_eq!(state.bytes_cleared, first);

        // Simulate placeholder drift: rewrite the cleared content to an
        // old-style placeholder that no longer equals the current one — and
        // is LONGER, so a pass that went by text equality alone would
        // "save" bytes and clear it again.
        if let ContentBlock::ToolResult { content, .. } = &mut messages[1].content[0] {
            *content =
                "[result cleared by an earlier CodeSmith version; re-run the tool to see it again]"
                    .to_string();
        }
        let second = micro_compact_messages(
            &mut messages,
            &mut state,
            &SweepRules::compiled().keeping_recent_rounds(0),
        );
        assert_eq!(second, 0, "already-cleared id must not re-clear on drift");
        // bytes_cleared reflects the (empty) latest pass — the trigger
        // re-arms instead of latching.
        assert_eq!(state.bytes_cleared, 0);
        assert!(state.bytes_cleared < state.cache_trigger_threshold);
    }

    #[test]
    fn is_micro_compactable_tool_matches_known_tools() {
        let _guard = policy_test_lock();
        // Canonical registered names …
        assert!(is_micro_compactable_tool("read_file"));
        assert!(is_micro_compactable_tool("grep_files"));
        assert!(is_micro_compactable_tool("file_search"));
        assert!(is_micro_compactable_tool("fetch_url"));
        assert!(is_micro_compactable_tool("exec_shell"));
        assert!(is_micro_compactable_tool("web_search"));
        // … and the legacy spellings, for resumed pre-rename transcripts.
        assert!(is_micro_compactable_tool("file_read"));
        assert!(is_micro_compactable_tool("grep"));
        assert!(is_micro_compactable_tool("glob"));
        assert!(is_micro_compactable_tool("web_fetch"));
        assert!(!is_micro_compactable_tool("agent_open"));
        assert!(!is_micro_compactable_tool("unknown_tool"));
    }

    #[test]
    fn cleared_tool_results_are_recognized_across_placeholder_forms() {
        let _guard = policy_test_lock();
        let bare = DEFAULT_CLEARED_PLACEHOLDER;
        assert!(is_cleared_tool_result(bare));
        assert!(is_cleared_tool_result(&format!("head\n{bare}\ntail")));
        assert!(is_cleared_tool_result(EARLIER_CLEARED_PLACEHOLDER));
        assert!(!is_cleared_tool_result("file body"));
        assert!(!is_cleared_tool_result(""));

        use codesmith_agent::policy::{PolicyKind, publish_policies};
        use std::collections::HashMap;
        let mut set = HashMap::new();
        set.insert(
            PolicyKind::CompactPolicy,
            serde_json::json!({ "cleared_placeholder": "[gone]" }),
        );
        publish_policies(set);
        assert!(is_cleared_tool_result("[gone]"));
        assert!(!is_cleared_tool_result("file body"));
        codesmith_agent::policy::clear_published_policies();
    }

    #[test]
    fn should_trigger_returns_false_for_subagent() {
        // A fixture that DOES trigger for a main agent (positive control):
        // only then does the sub-agent refusal show the early return. A
        // one-word message triggers nothing for anyone.
        let _guard = policy_test_lock();
        let (sweep, state) = elision_sweep();
        let messages = vec![
            tool_use_msg("t1", "grep", serde_json::json!({})),
            tool_result_msg("t1", &"hit ".repeat(200)),
            msg("assistant", "done with that search"),
        ];
        let main_agent = should_trigger_micro_compact(&messages, &state, false, &sweep);
        let sub_agent = should_trigger_micro_compact(&messages, &state, true, &sweep);
        codesmith_agent::policy::clear_published_policies();
        assert!(
            main_agent,
            "positive control: the transcript triggers for a main agent"
        );
        assert!(!sub_agent);
    }

    /// A sweep set resolved from the opt-in `elide-uneventful` mod's
    /// compiled rule (the real port source), with the byte lane kept
    /// quiet so only the rule's presence-cadence can fire.
    fn elision_sweep() -> (SweepRules, MicroCompactState) {
        use codesmith_agent::policy::{PolicyKind, publish_policies};
        use std::collections::HashMap;
        let mut set = HashMap::new();
        set.insert(
            PolicyKind::CompactPolicy,
            serde_json::json!({
                "cache_trigger_threshold": 999_999, // keep the byte lane quiet
                "micro_compactable_tools": ["grep"],
            }),
        );
        publish_policies(set);
        (elision_rules(), MicroCompactState::default())
    }

    /// The opt-in `elide-uneventful` mod's compiled rule beside the
    /// compiled builtin rule, over whatever policy is current — publishes
    /// nothing, so it is safe beside tests that read the default policy
    /// without the policy lock.
    fn elision_rules() -> SweepRules {
        let m = codesmith_extensions::script::RhaiMod::load_source(
            "elide-uneventful",
            "Elide Uneventful",
            "0.1.0",
            include_str!("../../../extensions/src/script/builtin/elide_uneventful.rhai")
                .to_string(),
            codesmith_extensions::script::ModKvStore::ephemeral(),
            std::sync::Arc::new(codesmith_agent::extension::MessageProjectionHub::new()),
        )
        .expect("elide-uneventful compiles");
        let runner = codesmith_extensions::ExtensionRunner::new();
        runner.retain_mod(std::sync::Arc::new(m));
        // One-round fixtures: the window is closed so the rule, not the
        // window, decides.
        SweepRules::from_runner(Some(&std::sync::Arc::new(runner))).keeping_recent_rounds(0)
    }

    /// A state whose byte lane stays quiet, so only a script rule's
    /// presence can fire the trigger.
    fn quiet_byte_lane() -> MicroCompactState {
        MicroCompactState {
            cache_trigger_threshold: usize::MAX,
            ..MicroCompactState::default()
        }
    }

    /// omp-style elision cadence — the rule's compiled `eligible` closure
    /// decides: an uneventful completed-round result trips the trigger by
    /// presence; the live round and error-marker bodies never do; with
    /// the rule NOT loaded (compiled set), presence alone never trips.
    #[test]
    fn elision_rule_switches_the_trigger_by_presence() {
        let _guard = policy_test_lock();
        let (sweep, state) = elision_sweep();

        // Completed round: assistant tool_use → user result → assistant.
        let completed = vec![
            tool_use_msg("t1", "grep", serde_json::json!({})),
            tool_result_msg("t1", &"hit ".repeat(200)),
            msg("assistant", "done with that search"),
        ];
        assert!(
            should_trigger_micro_compact(&completed, &state, false, &sweep),
            "the loaded rule claims an uneventful completed-round result"
        );

        // Live round only (no assistant after the result) — stays intact.
        let live = vec![
            msg("assistant", "starting"),
            tool_use_msg("t2", "grep", serde_json::json!({})),
            tool_result_msg("t2", &"hit ".repeat(200)),
        ];
        assert!(
            !should_trigger_micro_compact(&live, &state, false, &sweep),
            "the live round is never an elision target"
        );

        // Error-marker bodies are never uneventful.
        let failing = vec![
            tool_use_msg("t3", "grep", serde_json::json!({})),
            tool_result_msg("t3", "error: pattern not found"),
            msg("assistant", "handled"),
        ];
        assert!(
            !should_trigger_micro_compact(&failing, &state, false, &sweep),
            "failure lines stay for later turns"
        );

        // Without the rule (the compiled set), presence alone never trips.
        assert!(
            !should_trigger_micro_compact(
                &completed,
                &MicroCompactState::default(),
                false,
                &SweepRules::compiled()
            ),
            "elision rides the loaded rule, not a host knob"
        );
        codesmith_agent::policy::clear_published_policies();
    }

    /// The elision clear dispatch: the script rule's placeholder claims
    /// the uneventful result; the error-marker result falls through to
    /// the compiled builtin rule's placeholder.
    #[test]
    fn elision_rule_claims_with_its_own_placeholder() {
        let _guard = policy_test_lock();
        let (sweep, _) = elision_sweep();

        let failing = format!("error: pattern invalid\n{}", "context ".repeat(40));
        let mut messages = vec![
            tool_use_msg("t1", "grep", serde_json::json!({})),
            tool_result_msg("t1", &"hit ".repeat(200)),
            tool_use_msg("t2", "grep", serde_json::json!({})),
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t2".into(),
                    content: failing.clone(),
                    is_error: Some(true),
                    content_blocks: None,
                }],
            },
            msg("assistant", "moving on"),
        ];
        let mut st = MicroCompactState::default();
        let cleared = micro_compact_messages(&mut messages, &mut st, &sweep);
        assert!(cleared > 0);
        let ContentBlock::ToolResult { content, .. } = &messages[1].content[0] else {
            panic!("expected tool result");
        };
        assert_eq!(content, "[Uneventful result elided]");
        let ContentBlock::ToolResult { content, .. } = &messages[3].content[0] else {
            panic!("expected tool result");
        };
        // The script rule refuses errors and the builtin rule — which the
        // dispatch falls through to — refuses them too.
        assert_eq!(content, &failing, "error results survive the builtin rule");

        codesmith_agent::policy::clear_published_policies();
    }

    /// A pass fired by the script rule's presence alone (byte/time lanes
    /// quiet) dispatches script rules only: the result the script rule
    /// refuses stays intact instead of falling through to the builtin rule.
    #[test]
    fn presence_fired_pass_keeps_the_builtin_rule_out() {
        let _guard = policy_test_lock();
        let (sweep, mut st) = (elision_rules(), quiet_byte_lane());

        let failing = format!("error: pattern invalid\n{}", "context ".repeat(40));
        let mut messages = vec![
            tool_use_msg("t1", "grep", serde_json::json!({})),
            tool_result_msg("t1", &"hit ".repeat(200)),
            tool_use_msg("t2", "grep", serde_json::json!({})),
            tool_result_msg("t2", &failing),
            msg("assistant", "moving on"),
        ];
        assert!(should_trigger_micro_compact(&messages, &st, false, &sweep));
        assert!(
            !builtin_cadence_due(&messages, &st, &sweep),
            "only the script rule's presence fired"
        );

        let cleared = micro_compact_messages(&mut messages, &mut st, &sweep.without_builtin());
        assert!(cleared > 0);
        let ContentBlock::ToolResult { content, .. } = &messages[1].content[0] else {
            panic!("expected tool result");
        };
        assert_eq!(content, "[Uneventful result elided]");
        let ContentBlock::ToolResult { content, .. } = &messages[3].content[0] else {
            panic!("expected tool result");
        };
        assert_eq!(content, &failing, "the builtin rule must not claim here");
    }

    /// The presence lane re-arms: once a pass has elided what the rule
    /// claims, the same history no longer trips the trigger.
    #[test]
    fn presence_trigger_does_not_latch_after_a_pass() {
        let _guard = policy_test_lock();
        let (sweep, mut st) = (elision_rules(), quiet_byte_lane());

        let mut messages = vec![
            tool_use_msg("t1", "grep", serde_json::json!({})),
            tool_result_msg("t1", &"hit ".repeat(200)),
            msg("assistant", "done with that search"),
        ];
        assert!(should_trigger_micro_compact(&messages, &st, false, &sweep));
        let cleared = micro_compact_messages(&mut messages, &mut st, &sweep.without_builtin());
        assert!(cleared > 0);
        assert!(
            !should_trigger_micro_compact(&messages, &st, false, &elision_rules()),
            "nothing is left for the rule to clear"
        );
    }

    #[test]
    fn time_trigger_fires_only_once_the_gap_has_elapsed() {
        let _guard = policy_test_lock();
        let gap = policy_read().time_trigger_gap_secs;
        let last_at = Instant::now();
        let over = last_at + std::time::Duration::from_secs(gap + 60);
        // Not due one second before the gap, due past it, never without a
        // recorded timestamp. `now` is passed in: nothing here needs a
        // monotonic clock older than the gap.
        assert!(!time_gap_due(
            Some(last_at),
            over - std::time::Duration::from_secs(61),
            gap
        ));
        assert!(time_gap_due(Some(last_at), over, gap));
        assert!(!time_gap_due(None, over, gap));
    }

    /// The lane itself, with a zero gap so no clock arithmetic or sleeping
    /// is involved: a recorded timestamp makes the cadence due at once.
    #[test]
    fn recorded_assistant_timestamp_switches_the_cadence_lane() {
        use codesmith_agent::policy::{PolicyKind, publish_policies};
        use std::collections::HashMap;
        let _guard = policy_test_lock();
        let mut set = HashMap::new();
        set.insert(
            PolicyKind::CompactPolicy,
            serde_json::json!({
                "cache_trigger_threshold": 999_999, // keep the byte lane quiet
                "time_trigger_gap_secs": 0,
                "micro_compactable_tools": [],
            }),
        );
        let messages = vec![msg("user", "test")];
        let fresh = MicroCompactState::default();
        let recorded = MicroCompactState {
            last_assistant_message_at: Some(Instant::now()),
            ..MicroCompactState::default()
        };
        publish_policies(set);
        let fresh_due = builtin_cadence_due(&messages, &fresh, &SweepRules::compiled());
        let recorded_due = builtin_cadence_due(&messages, &recorded, &SweepRules::compiled());
        codesmith_agent::policy::clear_published_policies();
        assert!(!fresh_due, "no timestamp, no time trigger");
        assert!(recorded_due, "a recorded timestamp makes the lane due");
    }

    #[test]
    fn micro_compact_clears_compactable_tool_results() {
        let _guard = policy_test_lock();
        let mut messages = vec![
            tool_use_msg("call-1", "file_read", json!({"path": "Cargo.toml"})),
            tool_result_msg("call-1", &"x".repeat(500)),
            msg("user", "question"),
            msg("assistant", "answer"),
        ];
        let mut state = MicroCompactState::default();

        let cleared = micro_compact_messages(
            &mut messages,
            &mut state,
            &SweepRules::compiled().keeping_recent_rounds(0),
        );

        assert!(cleared > 0);
        let ContentBlock::ToolResult { content, .. } = &messages[1].content[0] else {
            panic!("expected tool result");
        };
        assert_eq!(content, DEFAULT_CLEARED_PLACEHOLDER);
    }

    #[test]
    fn micro_compact_preserves_non_compactable_results() {
        let _guard = policy_test_lock();
        let mut messages = vec![
            tool_use_msg("call-1", "agent_open", json!({"prompt": "test"})),
            // Longer than the placeholder: only the tool-name rule keeps it.
            tool_result_msg("call-1", &"agent response content ".repeat(20)),
            msg("user", "question"),
        ];
        let mut state = MicroCompactState::default();

        let cleared = micro_compact_messages(&mut messages, &mut state, &SweepRules::compiled());
        assert_eq!(cleared, 0);

        let ContentBlock::ToolResult { content, .. } = &messages[1].content[0] else {
            panic!("expected tool result");
        };
        assert_eq!(
            content.as_str(),
            "agent response content ".repeat(20).as_str()
        );
        assert!(state.cleared_tool_ids.is_empty());
    }

    #[test]
    fn micro_compact_skips_small_results() {
        let _guard = policy_test_lock();
        let mut messages = vec![
            tool_use_msg("call-1", "file_read", json!({"path": "a.rs"})),
            tool_result_msg("call-1", "ok"), // shorter than placeholder
            msg("user", "question"),
        ];
        let mut state = MicroCompactState::default();

        let cleared = micro_compact_messages(&mut messages, &mut state, &SweepRules::compiled());
        assert_eq!(cleared, 0);
        // Byte-for-byte intact: a clobbered "ok" would save nothing and so
        // would still report 0 cleared.
        let ContentBlock::ToolResult { content, .. } = &messages[1].content[0] else {
            panic!("expected tool result");
        };
        assert_eq!(content, "ok", "a small result must be left intact");
        assert!(state.cleared_tool_ids.is_empty());
    }

    #[test]
    fn micro_compact_skips_already_cleared() {
        // A claiming rule whose placeholder is SHORTER than the cleared
        // text: only the placeholder-equality check keeps the result. With
        // the builtin rule alone the size guard would refuse it anyway.
        let _guard = policy_test_lock();
        let (sweep, mut state) = elision_sweep();
        let mut messages = vec![
            tool_use_msg("call-1", "grep", json!({})),
            tool_result_msg("call-1", DEFAULT_CLEARED_PLACEHOLDER),
            msg("assistant", "done"),
        ];

        let cleared = micro_compact_messages(&mut messages, &mut state, &sweep);
        codesmith_agent::policy::clear_published_policies();
        assert_eq!(cleared, 0, "a cleared result must not be cleared again");
    }

    #[test]
    fn micro_compact_sees_content_blocks_payloads() {
        let _guard = policy_test_lock();
        // Short `content` + large structured `content_blocks`: the payload
        // lives in the blocks, so both clearing and the trigger estimate
        // must count them (a content-only length made this uncompactable).
        let mut messages = vec![
            tool_use_msg("b1", "file_read", json!({"path": "a.rs"})),
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "b1".into(),
                    content: "see blocks".into(),
                    is_error: None,
                    content_blocks: Some(vec![json!({"blob": "x".repeat(4096)})]),
                }],
            },
        ];
        // A trailing assistant closes the round; the window is shut so the
        // blocks, not the window, are under test.
        messages.push(msg("assistant", "seen"));
        let sweep = SweepRules::compiled().keeping_recent_rounds(0);
        assert!(
            estimate_clearable_bytes(&messages, &MicroCompactState::default(), &sweep) >= 4_000,
            "estimate must count content_blocks bytes (net of the placeholder)"
        );

        let mut state = MicroCompactState::default();
        let cleared = micro_compact_messages(&mut messages, &mut state, &sweep);
        // 4KB of blocks minus the ~42-char placeholder still clears >4KB.
        assert!(cleared >= 4_000, "cleared bytes must include the blocks");
        let ContentBlock::ToolResult {
            content,
            content_blocks,
            ..
        } = &messages[1].content[0]
        else {
            panic!("expected tool result");
        };
        assert_eq!(content, DEFAULT_CLEARED_PLACEHOLDER);
        assert!(content_blocks.is_none());
    }

    #[test]
    fn policy_override_changes_placeholder_and_tool_set() {
        let _guard = policy_test_lock();
        // Publish an override, assert behavior follows, clear (the
        // snapshot is process-global — restore for the other tests).
        use codesmith_agent::policy::{PolicyKind, clear_published_policies, publish_policies};
        use std::collections::HashMap;
        let mut set = HashMap::new();
        set.insert(
            PolicyKind::CompactPolicy,
            serde_json::json!({
                "cache_trigger_threshold": 1,
                "micro_compactable_tools": ["custom_tool"],
                "cleared_placeholder": "[gone]",
                "keep_recent_rounds": 0,
            }),
        );
        publish_policies(set);

        assert!(is_micro_compactable_tool("custom_tool"));
        assert!(
            !is_micro_compactable_tool("exec_shell"),
            "default set replaced"
        );
        // Threshold 1 + any compactable bytes trips the cache trigger.
        let state = MicroCompactState::default();
        assert!(state.cache_trigger_threshold == 1);

        // A custom_tool result is cleared to the custom placeholder.
        let mut messages = vec![
            tool_use_msg("t1", "custom_tool", serde_json::json!({})),
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "x".repeat(100),
                    is_error: None,
                    content_blocks: None,
                }],
            },
            msg("assistant", "seen"),
        ];
        let mut st = MicroCompactState::default();
        let cleared = micro_compact_messages(&mut messages, &mut st, &SweepRules::compiled());
        // The return is bytes cleared: 100 original − 6 for "[gone]".
        assert_eq!(cleared, 94, "custom_tool result compacted");
        let ContentBlock::ToolResult { content, .. } = &messages[1].content[0] else {
            panic!("expected tool result");
        };
        assert_eq!(content, "[gone]");

        clear_published_policies();
    }

    /// dsh-style partial clear (decision point 3, "sweep before move"):
    /// with `keep_head_chars` / `keep_tail_chars` > 0, a cleared result
    /// keeps its head and tail around the placeholder — hits at the head
    /// of a search, errors at the tail of a shell log.
    #[test]
    fn keep_head_tail_keeps_the_around_placeholder() {
        let _guard = policy_test_lock();
        use codesmith_agent::policy::{PolicyKind, clear_published_policies, publish_policies};
        use std::collections::HashMap;
        let mut set = HashMap::new();
        set.insert(
            PolicyKind::CompactPolicy,
            serde_json::json!({
                "cache_trigger_threshold": 1,
                "micro_compactable_tools": ["grep"],
                "cleared_placeholder": "[cleared]",
                "keep_head_chars": 10,
                "keep_tail_chars": 5,
                "keep_recent_rounds": 0,
            }),
        );
        publish_policies(set);

        let body = format!("{}END", "x".repeat(100));
        let original_len = body.len();
        let mut messages = vec![
            tool_use_msg("t1", "grep", serde_json::json!({})),
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".into(),
                    content: body,
                    is_error: None,
                    content_blocks: None,
                }],
            },
            msg("assistant", "seen"),
        ];
        let mut st = MicroCompactState::default();
        let cleared = micro_compact_messages(&mut messages, &mut st, &SweepRules::compiled());
        let ContentBlock::ToolResult { content, .. } = &messages[1].content[0] else {
            panic!("expected tool result");
        };
        // head(10) + placeholder + tail(5), joined around the marker line.
        assert!(content.starts_with("xxxxxxxxxx"), "head kept: {content:?}");
        assert!(content.contains("[cleared]"), "marker rides: {content:?}");
        assert!(content.ends_with("xxEND"), "tail kept: {content:?}");
        // Bytes cleared is measured against the real replacement length.
        let replacement_len = 10 + 1 + "[cleared]".len() + 1 + 5;
        assert_eq!(cleared, original_len - replacement_len);

        // A result smaller than head+tail keeps everything (nothing to save).
        let mut small = vec![
            tool_use_msg("t2", "grep", serde_json::json!({})),
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t2".into(),
                    content: "short".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
        ];
        let mut st2 = MicroCompactState::default();
        let cleared_small = micro_compact_messages(&mut small, &mut st2, &SweepRules::compiled());
        assert_eq!(cleared_small, 0, "too small to benefit");

        clear_published_policies();
    }
}
