//! Pure-data guardrails for repeated tool-call loops and looping reasoning.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};

use serde_json::Value;

const IDENTICAL_CALL_BLOCK_THRESHOLD: u32 = 3;
const FAILURE_WARN_THRESHOLD: u32 = 3;
const FAILURE_HALT_THRESHOLD: u32 = 8;
/// Per-turn cap on extension turn-steers (`TurnStopping` `Cancel`s): each
/// steer resumes the turn with a full extra model round, so an
/// always-steer handler must not be able to spin the turn. The `max_steps`
/// bound also covers the resume loop; this cap is tighter and observable
/// (the engine logs the denied steer).
pub(crate) const MAX_TURN_STEERS: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptDecision {
    Proceed,
    Block(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutcomeDecision {
    Continue,
    Warn(String),
    Halt(String),
}

#[derive(Debug, Default, Clone)]
pub struct LoopGuard {
    call_counts: HashMap<(String, u64), u32>,
    failure_counts: HashMap<String, u32>,
    turn_steers: u32,
}

impl LoopGuard {
    pub fn record_attempt(&mut self, tool: &str, args: &Value) -> AttemptDecision {
        let key = (tool.to_string(), hash_args(args));
        let count = self.call_counts.entry(key).or_insert(0);
        *count = count.saturating_add(1);
        if *count >= IDENTICAL_CALL_BLOCK_THRESHOLD {
            return AttemptDecision::Block(format!(
                "This call (`{tool}`) has already been made {count} times this turn with the same arguments — try a different approach or change the arguments."
            ));
        }
        AttemptDecision::Proceed
    }

    pub fn record_outcome(&mut self, tool: &str, ok: bool) -> OutcomeDecision {
        let failures = self.failure_counts.entry(tool.to_string()).or_insert(0);
        if ok {
            *failures = 0;
            return OutcomeDecision::Continue;
        }

        *failures = failures.saturating_add(1);
        if *failures >= FAILURE_HALT_THRESHOLD {
            return OutcomeDecision::Halt(format!(
                "Stop retrying `{tool}` - it has failed {failures} consecutive times. Choose a different approach."
            ));
        }
        if *failures == FAILURE_WARN_THRESHOLD {
            return OutcomeDecision::Warn(format!(
                "Tool `{tool}` has failed {failures} consecutive times this turn."
            ));
        }
        OutcomeDecision::Continue
    }

    /// Record one extension turn-steer (a `TurnStopping` `Cancel` the host
    /// is about to honor) and decide whether the turn may resume on it:
    /// `true` while under the [`MAX_TURN_STEERS`] cap, `false` once it is
    /// exhausted (the caller drops the steer and takes the default
    /// terminal path). Counted per turn — the guard is per-run.
    pub fn record_turn_steer(&mut self) -> bool {
        self.turn_steers = self.turn_steers.saturating_add(1);
        self.turn_steers <= MAX_TURN_STEERS
    }
}

/// Streaming-reasoning repetition guard (pure data, one per stream). A
/// model stuck in a loop re-emits the same passage over and over — seen live
/// on GLM-5.4: one reasoning block ran to the whole 131K-token output cap
/// with a 60-char passage 25 times and the entire reasoning twice; a later
/// one repeated its full reasoning at 8 bytes per second before stalling.
///
/// Fed reasoning deltas only. Prose never legitimately recurs that densely,
/// while text output (code, tables, JSON, diffs) can — so text is
/// deliberately out of scope (known limitation), as is a cycle longer than
/// the window and a non-empty `ContentBlockStart` thinking payload (never
/// fed; the Anthropic shape starts empty).
///
/// Detection: every [`Self::CHECK_EVERY`] bytes received, the tail of the
/// rolling window (its last [`Self::NEEDLE_BYTES`] bytes, back to a char
/// boundary) is searched in the window; the stream is looping once that tail
/// occurs [`Self::REPEAT_THRESHOLD`] times in total. The needle is the *end*
/// of the buffer, so every other occurrence is a re-emission of what is
/// being emitted now. A passage repeated fewer times and then left behind
/// (a sentence muttered six times inside an otherwise productive stream, also
/// seen live) stays under the threshold. On detection the stream is aborted
/// into the round's `Partial` path, where the looped reasoning is discarded
/// and the request re-issued within the transparent-retry budget (it was
/// billed, so its usage still counts). Once that budget is spent on loops the
/// round's remaining attempts pass [`Self::off`]: a loop that survived every
/// re-issue is read as driven by the request rather than by the dice (a
/// re-issue relapses 2–4% of the time on live data, so four in a row is not
/// chance — seen on `thr_716950c3`, which ended the turn on the error), and
/// the stream runs to completion — the output-limit continuation tail takes
/// over if it never leaves the loop — instead of the turn ending on it
/// (ZCode `model-anomaly-fallbacks.md` §5.3).
#[derive(Debug, Default)]
pub(crate) struct ReasoningRepetitionGuard {
    window: String,
    since_check: usize,
    /// Set by [`Self::off`]: `push` reports nothing and keeps no window.
    off: bool,
}

impl ReasoningRepetitionGuard {
    const WINDOW_BYTES: usize = 64 * 1024;
    const NEEDLE_BYTES: usize = 256;
    const CHECK_EVERY: usize = 1024;
    const REPEAT_THRESHOLD: usize = 8;

    /// A guard that never fires — the round's re-issue budget is spent.
    pub(crate) fn off() -> Self {
        Self {
            off: true,
            ..Self::default()
        }
    }

    /// Feed one reasoning delta; `true` once the stream is looping.
    pub(crate) fn push(&mut self, delta: &str) -> bool {
        if self.off {
            return false;
        }
        self.window.push_str(delta);
        self.since_check += delta.len();
        if self.since_check < Self::CHECK_EVERY {
            return false;
        }
        self.since_check = 0;
        // Below this size the needle cannot recur often enough to count.
        if self.window.len() < Self::NEEDLE_BYTES * Self::REPEAT_THRESHOLD {
            return false;
        }
        // Keep the window bounded; cut on a char boundary so the search never
        // sees a partial character.
        if self.window.len() > Self::WINDOW_BYTES {
            let mut cut = self.window.len() - Self::WINDOW_BYTES / 2;
            while !self.window.is_char_boundary(cut) {
                cut += 1;
            }
            self.window.drain(..cut);
        }
        let mut start = self.window.len() - Self::NEEDLE_BYTES;
        while !self.window.is_char_boundary(start) {
            start -= 1;
        }
        let needle = &self.window[start..];
        self.window.match_indices(needle).count() >= Self::REPEAT_THRESHOLD
    }

    /// Leading words of [`Self::error`]: the stream round's `Partial` arm
    /// recognizes a loop by them (the reducer hands the error over as text).
    pub(crate) const ERROR_PREFIX: &'static str = "reasoning repetition loop";

    /// The stream error for a detected loop, with the numbers that fired.
    pub(crate) fn error(&self) -> String {
        format!(
            "{}: the last {} bytes of reasoning recurred {}+ times within {} KiB; aborting the stream",
            Self::ERROR_PREFIX,
            Self::NEEDLE_BYTES,
            Self::REPEAT_THRESHOLD,
            Self::WINDOW_BYTES / 1024
        )
    }
}

fn hash_args(args: &Value) -> u64 {
    let mut canonical = String::new();
    write_canonical_json(args, &mut canonical);
    let mut hasher = DefaultHasher::new();
    canonical.hash(&mut hasher);
    hasher.finish()
}

fn write_canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        Value::Number(value) => {
            let _ = write!(out, "{value}");
        }
        Value::String(value) => {
            out.push_str(&serde_json::to_string(value).expect("serializing string cannot fail"));
        }
        Value::Array(values) => {
            out.push('[');
            for (idx, item) in values.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        Value::Object(values) => {
            out.push('{');
            let mut entries = values.iter().collect::<Vec<_>>();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (idx, (key, item)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("serializing key cannot fail"));
                out.push(':');
                write_canonical_json(item, out);
            }
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A passage re-emitted until the tail recurs `REPEAT_THRESHOLD` times
    /// is a loop; the push that completes the threshold reports it.
    #[test]
    fn reasoning_guard_catches_a_passage_loop() {
        let mut guard = ReasoningRepetitionGuard::default();
        // ~1 KiB per push and non-periodic (each line carries its index), so
        // every push runs a check and the tail recurs exactly once per copy.
        let passage: String = (0..12)
            .map(|i| {
                format!(
                    "Step {i}: consider option {i} and its consequences for the caller before editing. "
                )
            })
            .collect();
        let mut looping = false;
        for _ in 0..ReasoningRepetitionGuard::REPEAT_THRESHOLD - 1 {
            looping |= guard.push(&passage);
        }
        assert!(
            !looping,
            "seven copies of the passage stay under the threshold"
        );
        assert!(
            guard.push(&passage),
            "the threshold-th recurrence of the same tail is a loop"
        );
        assert!(
            guard.error().contains("recurred 8+ times"),
            "{}",
            guard.error()
        );
    }

    /// Distinct reasoning never trips the guard, across window trims.
    #[test]
    fn reasoning_guard_ignores_distinct_reasoning() {
        let mut guard = ReasoningRepetitionGuard::default();
        for i in 0..3000 {
            assert!(
                !guard.push(&format!(
                    "Step {i}: consider option {i} and its consequences for the caller. "
                )),
                "distinct text at step {i} must not read as a loop"
            );
        }
        assert!(
            guard.window.len() <= ReasoningRepetitionGuard::WINDOW_BYTES,
            "window stays bounded: {}",
            guard.window.len()
        );
    }

    /// A sentence muttered six times and then left behind (seen live in a
    /// stream that went on to make a correct tool call) stays under the
    /// threshold.
    #[test]
    fn reasoning_guard_tolerates_a_sixfold_muttering() {
        let mut guard = ReasoningRepetitionGuard::default();
        let sentence = "`runAs(OID, () => s.suggest(1))`——service 在 `runAs` 内跑，断言的 `tr()` 在外。修法：把期望 reason 也放进同一个 `runAs` 里算。读测试体精确编辑。";
        for _ in 0..6 {
            assert!(!guard.push(sentence), "six repeats are not a loop");
        }
        assert!(!guard.push("Confirmed. Now editing the spec with edit_file."));
    }

    /// An `off` guard never fires and keeps no window — the budget-spent
    /// round's stream runs to completion unguarded.
    #[test]
    fn reasoning_guard_off_never_fires() {
        let mut guard = ReasoningRepetitionGuard::off();
        let passage: String = (0..12)
            .map(|i| {
                format!(
                    "Step {i}: consider option {i} and its consequences for the caller before editing. "
                )
            })
            .collect();
        for _ in 0..ReasoningRepetitionGuard::REPEAT_THRESHOLD * 2 {
            assert!(
                !guard.push(&passage),
                "an off guard must not report a loop"
            );
        }
        assert!(guard.window.is_empty(), "an off guard keeps no window");
    }

    #[test]
    fn third_identical_tool_call_is_blocked() {
        let mut guard = LoopGuard::default();
        let args = json!({"path": "src/main.rs"});

        assert_eq!(
            guard.record_attempt("read_file", &args),
            AttemptDecision::Proceed
        );
        assert_eq!(
            guard.record_attempt("read_file", &args),
            AttemptDecision::Proceed
        );

        let AttemptDecision::Block(message) = guard.record_attempt("read_file", &args) else {
            panic!("third identical call should be blocked");
        };
        assert!(message.contains("read_file"));
        assert!(message.contains("already been made 3 times"));
    }

    #[test]
    fn paginated_reads_are_not_false_positives() {
        let mut guard = LoopGuard::default();

        for offset in [0, 100, 200] {
            assert_eq!(
                guard.record_attempt(
                    "read_file",
                    &json!({"path": "src/main.rs", "offset": offset})
                ),
                AttemptDecision::Proceed
            );
        }
    }

    #[test]
    fn tool_failure_counter_warns_at_three_and_halts_at_eight() {
        let mut guard = LoopGuard::default();

        assert_eq!(
            guard.record_outcome("grep_files", false),
            OutcomeDecision::Continue
        );
        assert_eq!(
            guard.record_outcome("grep_files", false),
            OutcomeDecision::Continue
        );
        assert!(matches!(
            guard.record_outcome("grep_files", false),
            OutcomeDecision::Warn(message) if message.contains("failed 3 consecutive times")
        ));

        for _ in 4..8 {
            assert_eq!(
                guard.record_outcome("grep_files", false),
                OutcomeDecision::Continue
            );
        }
        assert!(matches!(
            guard.record_outcome("grep_files", false),
            OutcomeDecision::Halt(message) if message.contains("failed 8 consecutive times")
        ));
    }

    #[test]
    fn successful_tool_call_resets_failure_counter() {
        let mut guard = LoopGuard::default();

        assert_eq!(
            guard.record_outcome("grep_files", false),
            OutcomeDecision::Continue
        );
        assert_eq!(
            guard.record_outcome("grep_files", false),
            OutcomeDecision::Continue
        );
        assert_eq!(
            guard.record_outcome("grep_files", true),
            OutcomeDecision::Continue
        );
        assert_eq!(
            guard.record_outcome("grep_files", false),
            OutcomeDecision::Continue
        );
    }

    #[test]
    fn argument_hash_is_independent_of_object_key_order() {
        let mut guard = LoopGuard::default();

        assert_eq!(
            guard.record_attempt("read_file", &json!({"path": "a", "offset": 0})),
            AttemptDecision::Proceed
        );
        assert_eq!(
            guard.record_attempt("read_file", &json!({"offset": 0, "path": "a"})),
            AttemptDecision::Proceed
        );
        assert!(matches!(
            guard.record_attempt("read_file", &json!({"path": "a", "offset": 0})),
            AttemptDecision::Block(_)
        ));
    }

    #[test]
    fn turn_steers_are_capped_per_turn() {
        let mut guard = LoopGuard::default();
        for i in 1..=MAX_TURN_STEERS {
            assert!(
                guard.record_turn_steer(),
                "steer {i} of {MAX_TURN_STEERS} must be allowed"
            );
        }
        assert!(
            !guard.record_turn_steer(),
            "the steer past the cap must be denied"
        );
        assert!(!guard.record_turn_steer(), "and every one after it");
    }
}
