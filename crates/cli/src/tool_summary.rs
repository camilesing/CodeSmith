//! One-line summaries of tool args and outputs for terminal output.
//!
//! The retired ratatui transcript rendered rich cards; the exec runner and
//! the REPL event pump only need plain single-line summaries, which is what
//! lives here. The arg-summarizer's key priority (path, command, query,
//! prompt, text, pattern) mirrors the retired `tui/history.rs` behavior.
//!
//! Every cap here is a terminal-column budget (CJK counts as two columns),
//! not a character count: a 200-character CJK summary would otherwise occupy
//! 400 columns and defeat the one-line contract these summaries exist for.
//!
//! [`TranscriptView`] is the work-step display tier: how much of a call
//! prints (name only, one summary line, start line plus summary, or the
//! whole output). Known limitations: the REPL prints a call when it
//! finishes, never while it runs (`ToolCallProgress` is not rendered), and
//! `Verbose` prints whatever the tool returned to the model with no cap —
//! scrollback is the terminal's.

use serde_json::Value;

/// Keys whose values are credentials by definition and never render in a
/// summary line (the fallback path iterates arbitrary tool keys).
const SENSITIVE_ARG_KEYS: &[&str] = &[
    "token",
    "api_key",
    "apikey",
    "secret",
    "password",
    "authorization",
    "credential",
];

fn is_sensitive_arg_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_ARG_KEYS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Summarize tool-call arguments as `key: value` pairs for one line.
pub fn summarize_tool_args(input: &Value) -> Option<String> {
    let obj = input.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for key in [
        "path", "command", "query", "prompt", "text", "pattern", "url", "name",
    ] {
        if let Some(value) = obj.get(key) {
            parts.push(format!("{key}: {}", summarize_inline_value(value, 80)));
        }
    }
    if parts.is_empty() {
        // Fall back to the first few keys so unknown tools still show
        // something recognizable — but never a credential-shaped key.
        for (key, value) in obj
            .iter()
            .filter(|(key, _)| !is_sensitive_arg_key(key))
            .take(3)
        {
            parts.push(format!("{key}: {}", summarize_inline_value(value, 60)));
        }
    }
    Some(parts.join(", "))
}

fn summarize_inline_value(value: &Value, max_columns: usize) -> String {
    let text = match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    // Commands and URLs can carry inline credentials (`Bearer …`,
    // `?api_key=…`); a summary line lands on the terminal verbatim.
    let scrubbed = crate::doctor_llm::redact_credentials(&text);
    truncate_columns(&scrubbed, max_columns)
}

/// Summarize a tool output for one line: the first informative line,
/// truncated. Multiline outputs collapse to their first line plus a count.
pub fn summarize_tool_output(output: &str) -> String {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut lines = trimmed.lines().filter(|l| !l.trim().is_empty());
    let first = lines.next().unwrap_or("").to_string();
    let remaining = lines.count();
    let mut summary = truncate_columns(&first, 200);
    if remaining > 0 {
        summary.push_str(&format!(
            " (+{remaining} line{s})",
            s = if remaining == 1 { "" } else { "s" }
        ));
    }
    summary
}

/// Cap a summary in terminal columns, collapsing newlines first so the result
/// stays on one row.
fn truncate_columns(text: &str, max_columns: usize) -> String {
    crate::localization::truncate_to_width(&text.replace('\n', " ⏎ "), max_columns)
}

/// How much of each tool call the REPL prints — the work-step display
/// tiers, persisted as `transcript_view` and cycled by `Ctrl+O`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TranscriptView {
    /// The tool name alone; a failure still prints its error.
    #[default]
    Compact,
    /// One line when the call finishes: name, args, first output line.
    Standard,
    /// A line when the call starts, its first output line when it finishes.
    Detailed,
    /// `Detailed`, with the whole output when the call finishes.
    Verbose,
}

impl TranscriptView {
    /// The tier a configured value names; an unset value is the default.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "compact" => Some(Self::Compact),
            "standard" => Some(Self::Standard),
            "detailed" => Some(Self::Detailed),
            "verbose" => Some(Self::Verbose),
            _ => None,
        }
    }

    /// The `transcript_view` spelling of this tier.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Standard => "standard",
            Self::Detailed => "detailed",
            Self::Verbose => "verbose",
        }
    }

    /// The next tier on the `Ctrl+O` ring, wrapping after the last.
    pub fn next(self) -> Self {
        match self {
            Self::Compact => Self::Standard,
            Self::Standard => Self::Detailed,
            Self::Detailed => Self::Verbose,
            Self::Verbose => Self::Compact,
        }
    }

    /// Whether a call prints its `⏺ name(args)` line when it starts; the
    /// summarized tiers stay silent until the call finishes.
    pub fn prints_start_line(self) -> bool {
        matches!(self, Self::Detailed | Self::Verbose)
    }

    /// Whether a finished call prints its whole output instead of a summary.
    pub fn prints_full_output(self) -> bool {
        self == Self::Verbose
    }
}

/// When a `Ctrl+O` deviation from the configured work-step tier folds back
/// to it — the terminal's collapse timing, persisted as `collapse_timing`.
/// The terminal is append-only, so a collapse only returns what prints from
/// then on to the configured tier; lines already on screen stay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CollapseTiming {
    /// As soon as the answer ends. A turn that was cancelled or failed
    /// keeps the steps where they are, open to inspect.
    Completion,
    /// When the next message is sent.
    #[default]
    NextInput,
}

impl CollapseTiming {
    /// The timing a configured value names; an unset value is the default.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "next_input" => Some(Self::NextInput),
            "completion" => Some(Self::Completion),
            _ => None,
        }
    }

    /// The `collapse_timing` spelling of this timing.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completion => "completion",
            Self::NextInput => "next_input",
        }
    }

    /// When a deviation folds, for the `Ctrl+O` notice.
    pub(crate) fn fold_hint(self) -> &'static str {
        match self {
            Self::Completion => "collapses when the answer ends",
            Self::NextInput => "collapses on your next message",
        }
    }
}

/// How many completed tool calls the REPL keeps for `/expand` replay.
pub const TOOL_LOG_CAP: usize = 200;

/// Cap on replayed output lines per tool call (`/expand`, Ctrl+O replay).
pub const DETAIL_MAX_LINES: usize = 50;

/// One recorded tool call: enough to re-render its summary line or reprint
/// full detail later (`/expand`, the `Ctrl+O` replay).
#[derive(Debug, Clone)]
pub struct ToolCallRecord {
    /// Position in the session-wide log, 1-based (`/expand <n>` addresses it).
    pub seq: usize,
    /// Turn index the call ran in (`ReplState::tool_log_turn`).
    pub turn: usize,
    pub name: String,
    /// One-line arg summary (`summarize_tool_args`), when the call had args.
    pub args_summary: Option<String>,
    /// Full output content on success.
    pub output: Option<String>,
    /// Error text on failure.
    pub error: Option<String>,
    /// Output lines of this call already printed in detail — live under
    /// `Verbose`, or by a `Ctrl+O` replay. `usize::MAX`: nothing left to
    /// reprint, so a replay skips it and cycling on never duplicates output.
    pub detail_shown: usize,
}

/// Multi-line detail block for one recorded tool call — the `/expand` and
/// Ctrl+O replay form. Uncolored; callers style it. Output is capped at
/// `max_lines` with a remainder note.
pub fn tool_detail_block(record: &ToolCallRecord, max_lines: usize) -> String {
    tool_detail_block_from(record, 0, max_lines)
}

/// [`tool_detail_block`] with the first `skip` output lines left out — the
/// `Verbose` continuation of a call an earlier `Detailed` replay cut off.
pub fn tool_detail_block_from(record: &ToolCallRecord, skip: usize, max_lines: usize) -> String {
    let args = record
        .args_summary
        .as_deref()
        .filter(|summary| !summary.is_empty())
        .map(|summary| format!("({summary})"))
        .unwrap_or_default();
    let mut block = if skip == 0 {
        format!("#{} {}{}", record.seq, record.name, args)
    } else {
        format!("#{} {}{} … continued", record.seq, record.name, args)
    };
    match (&record.output, &record.error) {
        // Partial output before a failure is a real record shape (stdout
        // captured, then the call errored): render both, never drop the
        // error — a failed call must not replay as a success.
        (Some(output), Some(error)) => {
            push_output_lines(&mut block, output, skip, max_lines);
            block.push_str("\n  error: ");
            block.push_str(error);
        }
        (Some(output), None) => push_output_lines(&mut block, output, skip, max_lines),
        (None, Some(error)) => {
            block.push_str("\n  error: ");
            block.push_str(error);
        }
        (None, None) => block.push_str("\n  (no output)"),
    }
    block
}

/// Append a call's output to `block`, indented and capped at `max_lines`
/// with a remainder note; no output reads as `(no output)`.
fn push_output_lines(block: &mut String, output: &str, skip: usize, max_lines: usize) {
    let lines: Vec<&str> = output.lines().collect();
    if lines.is_empty() {
        block.push_str("\n  (no output)");
        return;
    }
    let rest = lines.len().saturating_sub(skip);
    let shown = rest.min(max_lines);
    for line in lines.iter().skip(skip).take(shown) {
        block.push_str("\n  ");
        block.push_str(line);
    }
    if rest > shown {
        block.push_str(&format!("\n  … (+{} more lines)", rest - shown));
    }
}

/// A finished call's output for the `Verbose` tier: every line, in order,
/// uncapped. Blank output is the `ok` the summarized tiers print.
pub fn verbose_output_lines(output: &str) -> Vec<String> {
    if output.trim().is_empty() {
        return vec!["ok".to_string()];
    }
    output.lines().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    fn record(output: Option<&str>, error: Option<&str>) -> ToolCallRecord {
        ToolCallRecord {
            seq: 3,
            turn: 2,
            name: "read_file".to_string(),
            args_summary: Some("path: src/main.rs".to_string()),
            output: output.map(str::to_string),
            error: error.map(str::to_string),
            detail_shown: 0,
        }
    }

    #[test]
    fn detail_block_caps_output_lines() {
        let rec = record(Some("l1\nl2\nl3\nl4"), None);
        let block = tool_detail_block(&rec, 2);
        assert!(block.contains("#3 read_file(path: src/main.rs)"));
        assert!(block.contains("\n  l1"));
        assert!(block.contains("\n  l2"));
        assert!(!block.contains("l3"));
        assert!(block.contains("(+2 more lines)"));
    }

    /// Partial output followed by a failure must replay BOTH — the old
    /// `(Some(output), _)` arm dropped the error and replayed the failed
    /// call as a success.
    #[test]
    fn detail_block_keeps_error_alongside_partial_output() {
        let rec = record(Some("partial stdout"), Some("tool failed"));
        let block = tool_detail_block(&rec, 10);
        assert!(block.contains("partial stdout"), "output still shown");
        assert!(block.contains("error: tool failed"), "error not dropped");
    }

    #[test]
    fn detail_block_shows_error_and_empty_output() {
        let err = record(None, Some("boom"));
        assert!(tool_detail_block(&err, 10).contains("error: boom"));
        let empty = record(Some(""), None);
        assert!(tool_detail_block(&empty, 10).contains("(no output)"));
        let bare = record(None, None);
        assert!(tool_detail_block(&bare, 10).contains("(no output)"));
    }

    #[test]
    fn cjk_output_preview_is_capped_by_columns() {
        // 150 CJK characters are 300 terminal columns. The one-line cap is a
        // column budget, so the preview must not reach twice its width.
        let summary = summarize_tool_output(&"中".repeat(150));
        assert!(
            summary.width() <= 200,
            "one-line summary ran to {} columns: {summary:?}",
            summary.width()
        );
    }

    #[test]
    fn detail_block_omits_empty_args() {
        let mut rec = record(Some("ok"), None);
        rec.args_summary = None;
        assert!(tool_detail_block(&rec, 10).starts_with("#3 read_file\n"));
    }

    #[test]
    fn summaries_redact_inline_credentials() {
        let args = serde_json::json!({
            "command": "curl -H 'Authorization: Bearer sk-live-abc' https://x/?api_key=sekrit"
        });
        let summary = summarize_tool_args(&args).unwrap();
        assert!(!summary.contains("sk-live-abc"), "bearer leaked: {summary}");
        assert!(!summary.contains("sekrit"), "api_key leaked: {summary}");

        // Credential-shaped keys never render in the fallback path either.
        let fallback = serde_json::json!({ "token": "sk-live-abc", "label": "upload" });
        let summary = summarize_tool_args(&fallback).unwrap();
        assert!(!summary.contains("sk-live-abc"), "token leaked: {summary}");
        assert!(
            summary.contains("label"),
            "non-sensitive fallback lost: {summary}"
        );
    }

    #[test]
    fn transcript_view_ring_visits_every_tier_and_wraps() {
        use TranscriptView::{Compact, Detailed, Standard, Verbose};
        assert_eq!(Compact.next(), Standard);
        assert_eq!(Standard.next(), Detailed);
        assert_eq!(Detailed.next(), Verbose);
        assert_eq!(Verbose.next(), Compact, "the ring wraps");
        assert_eq!(
            TranscriptView::default(),
            Compact,
            "compact is the default tier"
        );
        // Only the tiers that open each call with a ⏺ line finish it with a
        // ⎿ line; only Verbose swaps that summary for the whole output.
        for view in [Compact, Standard, Detailed, Verbose] {
            assert_eq!(
                view.prints_start_line(),
                matches!(view, Detailed | Verbose),
                "{view:?}"
            );
            assert_eq!(view.prints_full_output(), view == Verbose, "{view:?}");
        }
    }

    #[test]
    fn transcript_view_parses_its_config_spelling() {
        for view in [
            TranscriptView::Compact,
            TranscriptView::Standard,
            TranscriptView::Detailed,
            TranscriptView::Verbose,
        ] {
            assert_eq!(TranscriptView::parse(view.as_str()), Some(view));
            let padded = format!("  {} ", view.as_str()).to_uppercase();
            assert_eq!(TranscriptView::parse(&padded), Some(view));
        }
        // A settings file written before the key existed parses it as "".
        assert_eq!(TranscriptView::parse(""), Some(TranscriptView::Compact));
        assert_eq!(TranscriptView::parse("fancy"), None);
    }

    #[test]
    fn collapse_timing_parses_its_config_spelling() {
        use CollapseTiming::{Completion, NextInput};
        assert_eq!(
            CollapseTiming::default(),
            NextInput,
            "next_input is the default timing"
        );
        for timing in [Completion, NextInput] {
            assert_eq!(CollapseTiming::parse(timing.as_str()), Some(timing));
            let padded = format!("  {} ", timing.as_str()).to_uppercase();
            assert_eq!(CollapseTiming::parse(&padded), Some(timing));
        }
        // A settings file written before the key existed parses it as "".
        assert_eq!(CollapseTiming::parse(""), Some(NextInput));
        assert_eq!(CollapseTiming::parse("soon"), None);
    }

    /// The block takes its cap — and a continuation start — as arguments. The
    /// replay path that passes them (`interactive::render`) has its own tests.
    #[test]
    fn verbose_output_is_every_line_and_the_block_honours_its_cap() {
        let body: String = (1..=80).map(|n| format!("line {n}\n")).collect();
        let lines = verbose_output_lines(&body);
        assert_eq!(lines.len(), 80);
        assert_eq!(lines[79], "line 80");
        // Blank output reads as the `ok` the summarized tiers print.
        assert_eq!(verbose_output_lines("  \n\t"), vec!["ok".to_string()]);

        let rec = record(Some(body.trim_end()), None);
        assert!(
            tool_detail_block(&rec, DETAIL_MAX_LINES).contains("(+30 more lines)"),
            "the capped block keeps a remainder note"
        );
        let uncapped = tool_detail_block(&rec, usize::MAX);
        assert!(uncapped.ends_with("\n  line 80"), "{uncapped}");
        assert!(!uncapped.contains("more lines"));

        // A continuation names itself and starts after the lines already
        // printed.
        let rest = tool_detail_block_from(&rec, DETAIL_MAX_LINES, usize::MAX);
        assert!(
            rest.starts_with("#3 read_file(path: src/main.rs) … continued\n  line 51\n"),
            "{rest}"
        );
        assert!(
            rest.ends_with("\n  line 80") && !rest.contains("\n  line 50\n"),
            "{rest}"
        );
    }
}
