# CodeSmith agent guidance

Packages `codesmith-*`, storage `~/.codesmith/`. This file is capped at 8192
bytes: add a rule only by cutting or tightening one. Keep it durable: derive
release, provider, branch, and flake state from the repo, tests, CI, and
issues, never from memory. The nearest scoped `AGENTS.md` adds path rules. Repo
map: `docs/ARCHITECTURE.md` (boundary note at top), `CONTRIBUTING.md`,
`docs/HARNESS.md`, `docs/MODS.md`. Docs are bilingual pairs (`X.md` +
`X_cn.md`): update both or neither.

## The ponytail method

Ponytail (dietrichgebert/ponytail): the best code is the code you never wrote.
After reading the call sites, stop at the first rung that answers: need to
exist? already in the codebase? stdlib? native platform? installed dependency?
one line? only then, the minimum that works. Never cut at any rung:
trust-boundary validation, data-loss handling, security, accessibility.

An abstraction must delete caller code; one that is pure obligation gets built,
adopted once, abandoned. Migrate the last consumer or do not start; narrow the
slice, never the adoption. The standing `#[allow(dead_code)]` count is the
receipt (`scripts/verify-deadcode-budget.py`).

No speculative hardening: get buy-in on the concrete failure mode, likelihood,
and cost before adding complexity for a theoretical race.

## Working rules

- Inspect status and existing consumers before editing; preserve unrelated,
  dirty, and untracked work; search for symbols before reviving an old branch.
- Before adding a `model_*`, `*_config`, `provider_*`, or "bridge"/"mirror"/
  "stage" module, grep for the existing thing and edit it; a new layer names the
  predecessor it replaces.
- Commit to `main` only from a current, clean checkout owning the files; shared
  checkouts partition by file, stage only their paths, retry `index.lock`. Fresh
  worktrees are for conflicting, dirty, stale, or independent lanes. Commit
  permission never implies push, merge, tag, release, or deploy.
- Commit messages: `type(scope): what changed`, max 200 characters with body,
  credit trailers never cut (CONTRIBUTING.md); evidence in the PR body.
- A local-only task stays fully offline: no browsing, GitHub, remote Git,
  downloads, installs, provider calls, or source/diff transmission; record the
  missing external receipt.
- Providers and models are provider-neutral: `rig-core` is a swappable
  implementation behind `crates/agent`'s `LlmClient` / `Tool` traits.
- Compatibility identifiers (`codesmith`, protocol names, `~/.codesmith/` keys)
  change only through an explicit migration.
- Never rewrite published history, retag a release, force-push a shared ref, or
  publish without explicit authorization; preserve human contributor credit.
- Model-visible means logged: whatever reaches a model request must be
  reconstructable from the session log, and new model-visible input needs a
  session event; when presentation and record disagree, the record is right.
- Misconfiguration fails loud: at load when self-contained, else at the earliest
  resolvable point. Never silently skip a missing referent.
- Write down what a design does not do, beside what it owns.
- Agents do not comment on issues or PRs (founder, 2026-09-22): evidence in the
  PR body, claims in Linear, no replies to review bots; sole exception: closing
  or superseding a human contributor's PR or issue, one sentence with the link.
  Review workflows stay disabled unless the founder re-enables them.
- A user feature lands with its docs: a new command, preset, `[features]` flag,
  or provider updates `docs/CLI.md` and the owning guide (both languages) in the
  same change; environment-specific behavior belongs in the owning `docs/` file.
- `close`/`fix`/`resolve #N` only when you mean it (GitHub closes on merge even
  inside "does not close"); otherwise `Refs #N`.
- Keep new enforcement dry-run unless explicitly approved.
- Verify consumers before removing a "looks-dead" module (`zones.rs`,
  `remember.rs`, `agent_memory/` are live).

## Landing other people's work; merging under a gate

- Their PR merging as itself is the goal: review it, help it rebase, or fix it on
  their branch; harvesting it as our own commit is the fallback for a branch that
  cannot merge in time (CONTRIBUTING.md "How Your Contribution Lands"). Never
  make a contributor rebase around our churn.
- Credit is mechanical: authorship and `Co-authored-by` use the contributor's
  GitHub-linked address; a harvested landing carries `Harvested from PR #N by
  @handle` so the auto-close workflow closes their PR with credit.
- A gate is its artifact: a rail merging only on a passing record needs a record
  saying PASS at merge time; write judgement into the artifact, never merge past
  it. Read the review thread, not the check rollup; resolve an ambiguous
  artifact, never the merge.

## Current contracts

- The framework group (the crates named in that boundary note) must not depend on
  other workspace crates (`scripts/check-framework-deps.py`; dev-dependencies
  exempt); need what an implementation crate owns? Define the trait in a
  framework crate and invert.
- A new capability is a seam triple (framework definition, implementation
  provider, consumer) listed in `scripts/capability-graph.py`. An
  `ExtensionEvent` emit-site change regenerates `docs/EVENT_MATRIX.md`, a
  protocol or config type change `docs/schemas/*.json`
  (`CODESMITH_UPDATE_SCHEMA=1`); CI checks freshness.
- One loop drives every agent: `HostAgentExecutor` behind the `AgentExecutor`
  seam, alternates as `TurnExecutorRegistry` entries (script loops included, via
  `register_loop`), never a second engine loop, child loop, or wire-in fork
  (`scripts/verify-single-turn-loop.py`). Delegation rides `DelegatedTool`, not a
  loop branch; every running turn holds a `TurnLease`.
- Sub-agents (`agent_open`/`agent_eval`/`agent_close`, `workflow`) and the sole
  `BASE_PROMPT` (`codesmith-prompts`) are as documented there; no swarm-style
  mesh.
- System prompt + tool catalog are a session-pinned cache prefix
  (`agent-runtime/src/prefix_cache.rs`): never splice a volatile fact into the
  prefix, append it as a user-role message; new contributors state their cache
  effect.
- Idle wake: a host enabling `idle_wake` must read the event channel while idle;
  new wakeup-flagged producers register in `inbox::followup_wake_pending`
  (`engine/inbox.rs`), nowhere else.
- Code on the Tokio runtime (tool handlers, engine tasks, UI event loop, anything
  reached via `async`) must not block inline: use `tokio::fs` / `tokio::process`,
  `spawn_blocking`, or a dedicated thread.

## Code, migrations, and evidence

- Product intent and observed behavior outrank a test's preferred shape. Fix the
  product; never contort production code to keep a brittle assertion green.
- Code first, then tests. Never write tests first or practice TDD here; this
  overrides any skill that mandates it, including superpowers
  `test-driven-development`. Tests gate a push, not the design.
- Quote the real `test result: N passed; M failed` line and confirm `N > 0` for
  tests covering the change (`cargo test <filter>` exits 0 having run zero
  tests); audit a hand-rolled scorer by the counts it evaluated.
- A regression test must be shown failing without the fix.
- Tests are selective evidence: keep one only when it cheaply protects a
  high-risk behavior (safety, data integrity, protocol compatibility, a
  reproduced regression); rewrite or remove tests that duplicate coverage, freeze
  internals, overspecify, or preserve obsolete behavior. Never weaken a real
  safety assertion to pass a gate. Run only the tests covering the change.
- Declared migrations are one-way: new work uses the replacement spine and
  touched legacy code moves toward it. A compatibility path exists only for a
  real external contract, labeled as such.
- Batch edits; compile once: `cargo check` and test builds take minutes, so read
  precisely, write every edit a slice needs, then compile and test together.
- Report commands actually run, distinguishing source, local tests, artifacts,
  CI, and release.
