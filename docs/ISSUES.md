# Issue Ledger

This file is the single consolidated record of every issue reference found
in the codebase and its documentation.

**Inclusion policy:**

- References to **this repository's GitHub issues** (`#N` numbers and
  `github.com/camilesing/CodeSmith/issues` links) are treated as non-existent
  and are deliberately **not** cataloged. Where a passage described a real
  problem but carried such a number, the description is recorded here with
  the number stripped.
- Everything else is cataloged: the internal `CX#N` numbering, security
  reports (HackerOne, GHSA advisories), cross-repo `Whalescale#N`
  references, and un-numbered known issues / TODOs / limitations.
- `.zcode/plans/` (local tooling session artifacts) is out of scope, as
  are the untracked working artifacts under `docs/superpowers/plans/`.
- Citations to pre-fork history point at
  `docs/legacy/CHANGELOG-upstream.md` (the pre-fork root changelog,
  preserved verbatim); the root `CHANGELOG.md` covers post-fork changes
  only.

Record new issue references here instead of pointing at the GitHub
tracker. The upstream CodeWhale repository (`Hmbown/CodeSmith`) is
unresolvable (404), so its issue numbers are unverifiable; numbers naming
upstream work appear in `docs/legacy/` (frozen history), in the citations
below, and — since the single-binary graft — in the migrated runtime-API
comments in `crates/cli` (the `#561`–`#564` quartet, section 3).
`docs/REVIEW_PIPELINE.md` and `docs/RLM_BRANCHING_ROADMAP.md` live under
`docs/legacy/`.

## 1. Internal `CX#N` references

Four internal design-issue numbers appeared in TUI comments. **No `CX#`
reference remains in the tree**: the ratatui TUI that carried them was
removed on 2026-10-11 (the line-REPL in `crates/cli` is the only
frontend), so every citation in this section is a dead path. The records
below are preserved as history; no `CX#1`–`CX#4` reference ever existed.

### CX#5 — streaming gate for fenced code blocks split across deltas

A fenced code block whose opener arrives split across stream deltas must
never expose a partial fence (e.g. `foo```rust` without the closing
fence) to the renderer. The streaming line buffer gates emission until the
opener is provably complete.

- `crates/tui/src/tui/streaming/line_buffer.rs:169` (acceptance scenario)

### CX#6 — width-independent parse vs width-dependent render

The renderer splits `parse` (width-independent block AST, cached per
transcript cell) from `render_parsed` (width-dependent wrap + span
styling), making resize a re-flow instead of a re-parse + re-flow. The
perf invariant is pinned by tests.

- `crates/tui/src/tui/markdown_render.rs:3` (module doc)
- `crates/tui/src/tui/markdown_render.rs:1378` (perf invariant)

### CX#7 — parallel tool calls render as one aggregated cell

Tool calls that run in parallel within a turn must mutate a single active
cell in place and render as ONE aggregated block (tool_routing), not one
cell per invocation. Tests lock the contract for the common parallel case.

- `crates/tui/src/tui/tool_routing.rs:63`
- `crates/tui/src/tui/ui/tests.rs:4743`
- `crates/tui/src/tui/ui/tests.rs:5061`
- `crates/tui/src/tui/ui/tests.rs:5151`

### CX#8 — live view compact vs transcript view full

Contract: the live (bottom) view keeps reasoning compact and caps tool
output; the transcript (scrollback) view shows the full body. Locked by
tests.

- `crates/tui/src/tui/history.rs:4571`

## 2. Security reports

### HackerOne report #3086545 — invisible Unicode prompt injection

Unicode Tag characters (block U+E0000–U+E007F, notably U+E0001 LANGUAGE
TAG) and zero-width characters (e.g. U+200B) are invisible to users but
are processed by the model — a hidden prompt-injection vector demonstrated
in the report. Defense: `partially_sanitize_unicode` /
`recursively_sanitize_unicode` NFKC-normalize and strip dangerous Unicode
(zero-width, bidi formatting, BOM, private-use, Tag block) from MCP
tool-call inputs, tool results, model context, and the transcript.
Design reference:
<https://embracethered.com/blog/posts/2024/hiding-and-finding-text-with-unicode-tags/>

- `crates/agent-runtime/src/sanitization.rs:6`
- `crates/agent-runtime/src/sanitization.rs:192` (U+E0001 vector)
- `crates/agent-runtime/src/engine/context.rs:322`
- `crates/agent-runtime/src/engine/host_executor.rs:372`
- `crates/agent-runtime/src/engine/host_executor.rs:1949`
- `crates/agent-runtime/src/engine/host_executor.rs:9791`
- `crates/agent-runtime/src/mcp.rs:3155`
- `docs/rfcs/extra-findings-01-unicode-sanitization.md:12` (file
  removed; record preserved here)
- `docs/legacy/CHANGELOG-upstream.md:64` (Unreleased sanitization entry)
- `docs/legacy/ROADMAP-upstream.md:1580` (read-file observe path)

### GHSA-72w5-pf8h-xfp4 — sub-agent default privileges must be opt-in

Tightened the default privileges of sub-agents created through
`task_create` (patched in v0.8.26). Regression guards pin the contract:
`allow_shell` / shell access must be opted into explicitly, and omitted
optional fields must not silently enable shell. The contract is the
`task_create` request field's, and still holds after the top-level
`allow_shell` config key was retired (the mode decides the shell now; see
[CONFIGURATION.md](CONFIGURATION.md)): a durable task runs unattended, so
its shell is opted into per task.

- `crates/cli/src/config.rs:2372`
- `crates/cli/src/config.rs:4552` (regression test)
- `crates/cli/src/task_manager.rs:577`
- `crates/cli/src/task_manager.rs:1595` (regression test)
- `docs/legacy/CHANGELOG-upstream.md:2690`

(The guards were grafted into `crates/cli` with the single-binary
consolidation; the citations previously pointed at the removed
`crates/tui/src/config.rs` / `crates/tui/src/task_manager.rs`.)

### GHSA-88gh-2526-gfrr — `fetch_url` network-target validation

Hardened the `fetch_url` tool's network-target validation (patched in
v0.8.26). Regression coverage pins parsing of bracketed IPv6 literals.

- `crates/tool-impls/src/tools/fetch_url.rs:369`
- `crates/tool-impls/src/tools/fetch_url.rs:720` (regression test)
- `docs/legacy/CHANGELOG-upstream.md:2688`

### Dependency-side advisories (for completeness)

Third-party upgrades recorded in the changelog, not defects of this
codebase:

- `docs/legacy/CHANGELOG-upstream.md:1985` — `next` 15.5.16 → 15.5.18 (GHSA-26hh-7cqf-hhc6,
  App Router middleware/proxy bypass via segment-prefetch routes) and a
  `mermaid` GHSA-family bump.

## 3. Cross-repo `Whalescale#N` references

The Whalescale desktop project tracks its integration needs in its own
issue numbers; the runtime API (now in `crates/cli/src/runtime_api.rs` /
`runtime_threads.rs` after the TUI removal) cites them at the
implementation sites. (Where a Whalescale number appeared paired with a
CodeSmith tracker number, the entry prose keeps only the Whalescale
number, per policy; the paired upstream tracker numbers `#561`–`#564`
now live in the migrated `crates/cli` comments and are recorded
separately at the end of this section.)

### Whalescale#420 — graceful MCP shutdown

`StdioTransport::shutdown` sends SIGTERM and gives stdio servers a brief
grace window before tokio's `kill_on_drop` fires SIGKILL; a drop fallback
covers pools that were never shut down explicitly and transports that
have no child process.

- `crates/agent-runtime/src/mcp.rs:739`
- `crates/agent-runtime/src/mcp.rs:880` (cited as `#420`)
- `crates/agent-runtime/src/mcp.rs:3294`
- `crates/agent-runtime/src/mcp.rs:5227` (cited as `#420`)
- `crates/agent-runtime/src/engine/mod.rs:962` (cited as `#420`)

### Whalescale#439 — toast-stack queue consistency

When multiple status toasts are queued, surface the older ones as a 1–2
line strip above the footer so a burst of events is not collapsed to a
single visible message (`TOAST_STACK_MAX_VISIBLE = 3`; the footer line
stays the most-recent).

No-longer-applicable, resolved by the TUI removal (2026-10-11): the toast
stack was ratatui-TUI rendering state, the cited files no longer exist,
and no `#439` reference remains in `crates/`. Record preserved here; the
only surviving `#439` reference is the frozen changelog entry.

- `crates/tui/src/tui/app.rs:3097` (dead path; file removed 2026-10-11)
- `crates/tui/src/tui/ui.rs:6540` (cited as `#439`; dead path)
- `crates/tui/src/tui/ui.rs:7779` (cited as `#439`; dead path)
- `docs/legacy/CHANGELOG-upstream.md:3755` ("Stacked toast overlay" entry)

### whalescale#255 — runtime API CORS allow-list

The runtime API gains configurable CORS origins for the Whalescale
desktop bridge: `[runtime_api] cors_origins` in `config.toml` plus the
`CODESMITH_CORS_ORIGINS` env var, extending the built-in dev origins
while preserving first-seen order. (Comments pair this with upstream
tracker `#561`.)

- `crates/cli/src/runtime_api.rs:78` (paired with `#561`)
- `crates/cli/src/runtime_api.rs:2054`
- `crates/cli/src/runtime_api.rs:3705` (paired with `#561`)
- `crates/cli/src/config.rs:850` (paired with `#561`)
- `crates/cli/src/config.rs:881` (paired with `#561`)
- `crates/cli/src/main_root.rs:711`
- `crates/cli/src/main_root.rs:1859` (paired with `#561`)
- `docs/legacy/CHANGELOG-upstream.md:3766` (runtime API quartet entry)

### whalescale#260 — `archived_only` thread filtering

Thread listing accepts `archived` / `status` / `archived_only` query
params so the desktop UI can request archived-only views. (Comments pair
this with upstream tracker `#563`.)

- `crates/cli/src/runtime_api.rs:216` (paired with `#563`)
- `crates/cli/src/runtime_api.rs:226` (paired with `#563`)
- `crates/cli/src/runtime_api.rs:3878` (paired with `#563`)
- `crates/cli/src/runtime_threads.rs:600` (paired with `#563`)

### whalescale#256 — `PATCH /v1/threads/{id}`

The runtime API accepts a PATCH endpoint so the UI can flip persistent
thread state (title, archived flag) without a full rewrite, with a
`schema_version` bump. (Comments pair this with upstream tracker
`#562`.)

- `crates/cli/src/runtime_api.rs:3791` (paired with `#562`)
- `crates/cli/src/runtime_threads.rs:631` (paired with `#562`)

### whalescale#261 — `GET /v1/usage` aggregation

Usage endpoint aggregates per-turn token and cost totals by day/model for
the desktop UI. (Comments pair this with upstream tracker `#564`.)

- `crates/cli/src/runtime_api.rs:3989` (paired with `#564`)
- `crates/cli/src/runtime_threads.rs:676` (paired with `#564`)
- `crates/cli/src/runtime_threads.rs:1040` (paired with `#564`)

### Upstream tracker `#561`–`#564` — runtime API quartet

The pre-fork changelog's "Runtime API quartet for whalescale-desktop
integration" (`docs/legacy/CHANGELOG-upstream.md:3762`–`3778`, also naming
`#567`) assigned one upstream tracker number per Whalescale feature, and
those numbers were grafted into `crates/cli` with the runtime API when the
TUI crate was removed. Per policy the entry prose above keeps only the
Whalescale numbers; the upstream numbers are recorded here because they
now appear in live code comments:

- **#561** (= whalescale#255, CORS allow-list) — resolution order
  `--cors-origin` flag > `CODESMITH_CORS_ORIGINS` env > `[runtime_api]
  cors_origins` (`crates/cli/src/config.rs:881`); extra origins stack on
  the built-in dev defaults, and invalid origins are skipped without
  aborting the layer build (`crates/cli/src/runtime_api.rs:3777`,
  regression tests at `:3705` and `:3777`).
- **#562** (= whalescale#256, `PATCH /v1/threads/{id}`) — PATCH accepts
  the extended field set (`allow_shell`, `trust_mode`, `auto_approve`,
  `model`, `mode`, `title`, `system_prompt`), each independently
  optional, empty string clears `title` / `system_prompt`
  (`crates/cli/src/runtime_api.rs:3791`); the additive `title` field on
  thread records dates to v0.8.10 without a schema bump
  (`crates/cli/src/runtime_threads.rs:146`).
- **#563** (= whalescale#260, `archived_only`) — `archived_only=true`
  returns archived-only threads, distinct from `include_archived=true`
  which returns both (`crates/cli/src/runtime_api.rs:3878`), backed by
  the `ThreadListFilter` enum (`crates/cli/src/runtime_threads.rs:600`).
- **#564** (= whalescale#261, `GET /v1/usage`) — aggregates per-turn
  token + cost by day/model; empty ranges yield empty buckets, never a
  404 (`crates/cli/src/runtime_api.rs:3989`,
  `crates/cli/src/runtime_threads.rs:676`, `:1040`).

## 4. Un-numbered known issues and TODOs in source

### TODO — route sub-agent permission requests to the approval dialog

The only `TODO` in the workspace. A sub-agent permission request
currently emits just a status message ("X needs permission for Y");
routing it to the real approval dialog waits on UI support.

- `crates/agent-runtime/src/engine/team_inbox.rs:97`

### OSC 8 rendering corruption (no tracker)

A Windows session reported stray bytes eating the leading column of the
next line and duplicating the composer panel during scroll (screenshot
showed `"eepseek-v4-flash"` with the leading `d` consumed and three
overlapping composer panels). v0.8.8 also surfaced macOS corruption
(`"526sOPEN"` instead of `"526   OPEN"`): OSC 8 wrappers emitted inside
ratatui `Span` content are handled byte-wise — the grapheme filter drops
the bare ESC byte but paints every other wrapper byte into a buffer cell,
drifting columns. Mitigation: OSC 8 links are default-off on every
platform until emitted out-of-band of the buffer pipeline; opt back in
via `[ui] osc8_links = true`. No tracking issue was ever created.

No-longer-applicable, resolved by the TUI removal (2026-10-11): the
ratatui buffer pipeline and the `osc8_links` knob lived in the removed
`crates/tui` rendering tree; no `osc8` reference remains in `crates/`.
Record preserved here.

- `crates/tui/src/tui/ui.rs:287`–`303` (dead path; file removed 2026-10-11)

### Word-wrap overflow for overlong tokens (fixed, pinned by tests)

The paragraph wrap (`render_line_with_links`) and code-block wrap
(`wrap_text`) were word-based: a single word wider than the available
width was placed alone on a line and silently overflowed the right edge —
long URLs, paths, hashes, and no-whitespace CJK runs all hit this. The
fix hard-breaks overlong words; the regression suite pins it at widths 40
and 80.

No-longer-applicable, resolved by the TUI removal (2026-10-11): the
markdown renderer and its wrap pins lived in the removed `crates/tui`
rendering tree. Record preserved here.

- `crates/tui/src/tui/markdown_render.rs:1761` (bug description; dead path)
- `crates/tui/src/tui/markdown_render.rs:1866` (code-block wrap pin; dead path)

### Paste must never auto-submit (QA guard)

Auto-submit would replace the composer with a "working / thinking"
status chip and clear the composer text; either signal in the PTY dump
means the bug fired.

No-longer-applicable, resolved by the TUI removal (2026-10-11): the PTY
QA harness exercised the removed ratatui composer. Record preserved
here.

- `crates/tui/tests/qa_pty.rs:241` (dead path; file removed 2026-10-11)

### Skill discovery ignored vendor-nested subdirectories (fixed, pinned)

Users organizing skills under vendor/category subdirectories (cloned
skill repos bundling several skills) were silently dropped by a
single-level `read_dir` sweep, which only ever surfaced
`<root>/<skill>/SKILL.md` and ignored `<root>/<vendor>/<skill>/SKILL.md`.

- `crates/agent-runtime/src/skills/mod.rs:1776` (bug description)
- `crates/agent-runtime/src/skills/mod.rs:1782` (regression test)

### Long-token row overflow in the pending-input preview

A token longer than the wrap budget is flushed as its own overflowing row
— deliberately, to avoid a long URL fanning out into N junk-ellipsis
rows (the known codex-TUI behavior this avoids).

No-longer-applicable, resolved by the TUI removal (2026-10-11): the
pending-input preview widget lived in the removed `crates/tui` rendering
tree. Record preserved here.

- `crates/tui/src/tui/widgets/pending_input_preview.rs:278` (dead path;
  file removed 2026-10-11)

## 5. Known issues, limitations, and deferred work in documents

GitHub tracker numbers from the original passages are stripped per
policy; descriptions and version context are kept.

### CHANGELOG "Known issues" sections

- **v0.8.32** (`docs/legacy/CHANGELOG-upstream.md:1869`) — terminal-native text selection can
  still be blocked while the agent is thinking or streaming. v0.8.32
  removed the noisy Shift-to-bypass-mouse-capture path (the "scroll
  demon"), but the replacement selection path was not complete yet; the
  text-selection fix was planned for v0.8.33.
- **v0.8.25** (`docs/legacy/CHANGELOG-upstream.md:2862`) — Windows 10 conhost flicker
  regression: the viewport-reset escape sequence added in v0.8.22 needs a
  Windows guard (deferred to v0.8.26). Snapshot system still snapshots
  every turn regardless of workspace changes (write-aware skip planned
  for v0.8.26). `▏` glyph leak in code blocks, mouse selection crossing
  the sidebar, drag-select edge auto-scroll, and mid-run MCP server
  stderr capture — all deferred to v0.8.26. Later entries show the
  drag-select auto-scroll, glyph, and MCP stderr fixes shipped in v0.8.26
  (`docs/legacy/CHANGELOG-upstream.md:2736`–`2753`), and cross-terminal flicker fixes in the
  v0.8.27–v0.8.29 range (`docs/legacy/CHANGELOG-upstream.md:2457`, `:2525`).
- **v0.8.24** (`docs/legacy/CHANGELOG-upstream.md:2957`) — Windows flicker/shake root cause:
  the viewport-reset sequence (`\x1b[r\x1b[?6l\x1b[H\x1b[2J\x1b[3J`) may
  trigger a full screen clear on every repaint under conhost; a platform
  guard or less aggressive sequence was needed.
- **v0.8.23** (`docs/legacy/CHANGELOG-upstream.md:3039`) — mid-run MCP server stderr is
  suppressed: a stdio server that spawns successfully but crashes later
  (e.g. during `initialize`) had no stderr capture; planned for v0.8.24,
  shipped in v0.8.26 (`docs/legacy/CHANGELOG-upstream.md:2744`).

### docs/INDEX.md — code-index v1 limitations

- `docs/INDEX.md:93` — references are name-based (lexical), not
  scope-resolved; the index is bound to the workspace root (worktree
  files not re-indexed in v1); background runtime threads run without the
  index; semantic search (`[index.semantic]`) is a reserved seam with no
  compiled backend.

### docs/SANDBOX.md — what the sandbox does NOT protect against

- `docs/SANDBOX.md` — section "What the sandbox does NOT protect against"
  (the file is under active edit; cite the heading, not the line number) —
  network attacks (Linux and Windows v1 leave
  network open), git hook / fsmonitor execution, memory attacks, timing
  side channels, resource exhaustion (no CPU, fd, or disk-I/O limits),
  kernel vulnerabilities, and supply chain. Platform-specific gaps:
  Linux seccomp whitelist may need updates for new syscalls; macOS
  Seatbelt profiles generated at runtime could be misconfigured to be
  too permissive.

### docs/KEYBINDINGS.md — configurable keymap deferred

No-longer-applicable: the KEYBINDINGS bilingual pair was deleted (commit
531536dd), and on 2026-10-11 the ratatui TUI whose keymap it catalogued
was removed — the line-REPL has no `tui.toml` keymap surface, and
`TuiPrefs` no longer exists. Record preserved here.

- `docs/KEYBINDINGS.md:155` (dead path; file deleted before the TUI
  removal) — configurable keymap and `tui.toml` remained deferred: the
  `TuiPrefs` struct and loader existed in `settings.rs` but were not
  wired at startup; the named-binding registry that would let
  `~/.codesmith/tui.toml` override individual entries was still pending.
  (Chinese mirror: `docs/KEYBINDINGS_cn.md:155`, also deleted.)

### docs/EXTENSIONS.md — disable takes effect on reload

- `docs/EXTENSIONS.md:134` — `/extension disable <id>` marks the extension
  disabled, but the effect lands on the next `/extension reload` (same
  reload caveat).

### Extension-system handoff (from the removed `docs/superpowers/todo.md`)

- The dylib-loading and events/handler-chains/live-reload phases are
  complete. Remaining phases are
  on-demand (no spec/plan yet): **registerProvider**,
  **Renderers**, **Shortcut + Flag**, and the **Embedding API**. The
  **EventBus** skeleton was deleted with zero consumers; inter-extension
  pub/sub returns only against a real need. Hot-load is
  permanently out. Flaky-test baselines recorded
  there: `streamable_http` (agent-runtime) and `runtime_api` (cli) —
  pre-existing, isolate-rerun if they fire.

### Cleanup backlog (from the removed `docs/plans/codebase-health.md`)

- Drive `allow(dead_code)` in
  `crates/agent-runtime/src/engine/` to zero (or attach a migration-issue
  link to each survivor); retire comments pointing at deleted code.
  Resolved by the TUI removal (2026-10-11): the TUI mirror modules
  (`tui/src/compaction/`, `tui/src/prompts.rs`, `tui/src/mcp.rs`,
  `tui/src/sandbox/`, `tui/src/execpolicy/`) no longer exist — the whole
  `crates/tui` crate was removed rather than merged.
- About 12 deprecated sub-agent tools
  (`agent_spawn`, `agent_result`, `agent_wait`,
  `delegate_to_agent`, …) are still registered in the catalog, costing
  tool-surface and prompt budget. Verified still live:
  `crates/cli/src/tools/subagent/mod.rs:2191` registers `agent_spawn`.

### docs/legacy/ROADMAP-upstream.md — known gaps and deferred re-wires

- **Thinking-only handling, by-design gaps** (`docs/legacy/ROADMAP-upstream.md:1922`–`1940`) —
  goal-continuation and inline-REPL resume branches are deferred (infra
  still live but unwired: `tool_state/goal.rs`, `repl/`); the
  placeholder `"(reasoning omitted)"` Thinking block for tool-call turns
  is not injected by the executor (DeepSeek thinking-mode requires
  `reasoning_content` on tool-call assistant messages). The seam-3
  parallel-dispatch gap named there as the last "still to come" item is
  closed (`crates/agent-runtime/src/engine/host_executor.rs:250`).
- **Compaction closure** (`docs/legacy/ROADMAP-upstream.md:1536`–`1565`) —
  summary-prompt merge and attachment reinject are wired;
  `post_compact_cleanup` is still deferred (merge-XOR-cleanup mutual
  exclusion plus divorced `CompactionProbe` slots); the read-file observe
  site has no production caller yet and is an independent follow-up.
- **Kept superseded members under `#[allow(dead_code)]`**
  (`docs/legacy/ROADMAP-upstream.md:1716`–`1722`) — `layered_context_checkpoint` (zero
  callers; kept for nav-aids re-wire reference), `Engine::recover_context_overflow`
  (capacity-cascade reference), the KoD cluster (Knowledge-on-Demand,
  planned), `rx_user_input` (paired lifetime with the tui sender),
  `tool_exec_lock` (couples to the deferred Gate-A CapacityController),
  `EarlyToolResult` / `EarlyToolTask` (speculative dispatch), and
  reserved `CancelReason` enum variants.

### Persistence pain points (from the removed `docs/rfcs/2189-persistence-sqlite.md`)

- The five pain points motivating the SQLite persistence RFC: listing threads/sessions/tasks
  requires scanning and deserializing every file; filtering requires full
  scans; no transactional consistency (a crash between saving a turn and
  its items can leave orphans); JSONL event replay is O(n) with no
  indexing; six different schema-version constants across four modules.
- state.db's `threads` / `messages` (with `thread_dynamic_tools` and
  `checkpoints`, cascading with their thread) are the v2 app-server's own
  conversation record, not a third transcript mirror (verified 2026-12):
  `codesmith-core`'s `ThreadManager` — driven only by `codesmith app-server`
  — writes thread metadata, the history items a client passes on
  spawn/resume/fork, and user prompts; `handle_prompt` calls no model, so no
  assistant output is ever stored. No transcript path reads them (the REPL
  resumes from `SavedSession` files and the journal; runtime-API threads write
  session snapshots), and the app-server keeps no other copy, so nothing can
  rebuild them: `StateStore::reset_derived` leaves them alone and the module
  docs list them as their own role. Recommendation: either retire the
  app-server's thread persistence in favour of the `SessionStore` seam the
  runtime-API threads use (one snapshot per completed turn, listings from the
  session catalog), after which the four tables and `ThreadManager` go, or —
  if the v2 protocol stays as is — keep them documented as that surface's
  record with the authored tables' backup semantics. Either way the
  app-server's `Runtime::handle_thread` / `handle_prompt` lock
  `thread_manager` and write SQLite inline on the Tokio runtime; they belong
  under `spawn_blocking` like every other `StateStore` caller.
