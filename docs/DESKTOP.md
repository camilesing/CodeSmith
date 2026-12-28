# CodeSmith Desktop

CodeSmith Desktop is a Tauri 2 app whose UI is a vendored copy of an upstream
open-source client (MIT; see `desktop/ui/vendor/THIRD_PARTY_NOTICES.md` for
the upstream license and provenance), mechanically rebranded and bridged onto
`codesmith serve --http`. It is what `--preset all` opens in place of the
terminal REPL (see [CLI.md](CLI.md) → "Desktop UI (preset `all`)").

## Architecture

```
Tauri App (desktop/)
├─ WebView (vendored client UI, 75-package closure)
│   ├─ our boot: the __CODESMITH_BOOT__ plugin graph + first-party brand row
│   └─ our connection carrier: unary rpc.call over HTTP; every stream rides
│        the vendored WebSocket mux (one socket per client)
│        POST /api/<endpoint> · ws /api/remote.mux ─► loopback bridge 127.0.0.1:1421
└─ Rust src-tauri: the client RPC bridge (the only protocol code we own)
    ├─ client RPC surface: session/* settings/* workspace/* commands/* …
    ├─ stream mux: open/item/end/cancel ↔ item/end/error per logical
    │   stream; the upgrade admits only the page origins
    ├─ event mapper: runtime SSE envelopes → client wire events
    │   (per-session monotone seq, strict assistant-stream revision +1,
    │    surfaceOp synthesis, numeric turn/step ordinals)
    ├─ $events waterfall: approval / user-question requests answered via
    │   POST /v1/approvals/{id} and /v1/user-input/{thread}/{input}
    └─ child process: `codesmith serve --http` (free port + fresh token;
       killed on `RunEvent::Exit` — a Force-Quit shell reports no exit and
       leaves its backend running)
```

- The frontend writes no new page UI beyond the boot assembly, the transport
  adapter, and the first-party plugin rows (the ticket-board and subagent-catalog
  header actions, the Presets settings section, and the global overview panel —
  all rendering the vendored primitives); every other pixel comes from the
  vendored bundles.
- Upward: client routes → runtime_api REST (`POST /v1/threads/{id}/queue`,
  `…/steer`, `…/interrupt`, `PATCH /v1/threads/{id}`, `GET /v1/models` …).
- Downward: the backend's SSE stream folds into client wire events and
  assistant-stream frames.
- Unimplemented endpoints answer `gateway/method-unavailable` (the client
  renders an error state; it never pretends success).

### Session history

The runtime API's thread list is a view over one conversation store plus the
runtime threads. CLI/ACP conversations live in `~/.codesmith/sessions/*.json`;
a session the desktop has never opened lists from that file (id, title,
workspace, model, mode, timestamps) and its detail projects turns/items from
the session on every read. Nothing is imported or copied when the server
starts. The thread id IS the saved session id, so a conversation started in
the terminal appears in the sidebar alongside UI-created ones (a directory
with no Workspace registration shows under Ungrouped) and `codesmith
--resume` addresses the same conversation.

A write — prompting, renaming, queuing, a goal action, a fork — materializes
the thread's runtime record on demand (queue, approvals, the live engine),
and a turn's completed transcript is written back into the same session file.
UI turns are therefore visible to `codesmith --resume`, CLI turns are visible
to the UI, and the runtime's turn/item files are the live execution
projection rather than a second conversation store. A top-level conversation
created in the UI gets its session file on its first completed turn.

The session stays authoritative for the conversation: a title/model/mode or
archive change is mirrored onto it, and history is read fresh from it on each
detail load. `POST /v1/sessions/{id}/resume-thread` remains as an explicit
materialization for clients that want the runtime record without a prompt.
Known limitation: single writer per session — a CLI and a serve process
resuming the same conversation concurrently last-write-wins.

## Vendor pipeline and rebranding

`desktop/scripts/vendor_client.py` copies the built client closure from a
local upstream checkout (located via `--upstream` or the
`CODESMITH_DESKTOP_UPSTREAM` environment variable) and then applies,
in order:

1. **VENDOR_PATCHES** — exact-string product patches: product copy and small
   behavior deltas (fail loud if the upstream string disappeared).
2. **REWRITES** — a mechanical, order-dependent table applied to every
   vendored text file: the upstream package scope → `@codesmith/*`, bundler
   identifiers, upstream globals → `__CODESMITH_*`, upstream env names →
   `CODESMITH_*`, product prose, and the lowercase upstream prefixes (CSS
   variables, storage keys, URL schemes) → `cds-`, a **length-preserving**
   rename so hard-coded offsets (`key.slice(21)`) stay valid. The table
   (exact source strings included) is recorded in `ui/vendor/VENDOR.json`
   (with the upstream commit and per-file hashes); re-running is a no-op.

The desktop's version displays (the sidebar brand badge and Settings →
General's current-version row) show the CLI version: patch pairs redirect
the vendored reads (upstream bakes its own build stamp into the built
bundles) to `globalThis.__CODESMITH_CLIENT_VERSION__`, which the boot entry
sets from the workspace `Cargo.toml` version (a vite define re-read on
every serve/build, so a version bump needs no re-vendor). The lib finds
anchor on the stamped literals, so an upstream rebuild fails loud in
VENDOR_PATCHES until they are updated.

The sidebar badge further suffixes the first 8 chars of the running
backend's build commit (`0.14.0-7a2f60ad`): the backend reports the short
SHA `build.rs` embedded through `GET /v1/runtime/info`, the bridge forwards
it as `GET /api/runtime.info`, and `transport.ts` publishes it as
`globalThis.__CODESMITH_CLIENT_COMMIT_HASH__` before the client mounts. It
tracks the backend actually running — rebuilding and restarting
`codesmith` moves it even when the UI bundle does not change (a vite-baked
hash would name the UI build instead).

`desktop/scripts/gen_boot_graph.mjs` then generates the boot graph
(`ui/src/boot-graph.generated.ts`) and stages the classic-script bundles —
with their compiled `assets/` — under `ui/public/plugins/`; a bundle that
addresses an asset which is not staged fails the stage.
`desktop/scripts/check_brand.py` enforces the
no-upstream-brand rule (exit 1 on any brand hit; only
`THIRD_PARTY_NOTICES.md` copyright lines and `VENDOR.json` provenance are
exempt). Run it after any vendor refresh:

```sh
python3 desktop/scripts/vendor_client.py && node desktop/scripts/gen_boot_graph.mjs
python3 desktop/scripts/check_brand.py
```

LICENSE texts are copied verbatim; the MIT notice and required attribution
live in `ui/vendor/THIRD_PARTY_NOTICES.md`.

## App icon

`desktop/src-tauri/icons/` carries the brand mark: `icon.png` (1024×1024,
the runtime/dev source) and `icon.icns` (the bundled macOS app, generated
from the PNG via an `icon.iconset` + `iconutil`). A bundled `.app` gets the
icon from the bundle; a dev run (`codesmith ui`, bare `cargo run`) is an
unbundled binary that would otherwise show the generic executable icon, so
`set_dock_icon` (`src-tauri/src/lib.rs`) sets it from the embedded PNG at
startup via AppKit — the `objc2` / `objc2-app-kit` / `objc2-foundation`
bindings tauri already pulls into the lock, used directly. It soft-fails:
a broken asset logs and keeps the default icon.

## Build and run

Requirements: Rust (repo toolchain), Node + pnpm, and a built `codesmith`
binary (`cargo build -p codesmith-cli`).

One command from anywhere inside the checkout runs the shell (step 3b below:
the UI embedded from `desktop/ui/dist`, built first when missing and the
shell recompiled when a newer dist outdates it; release profile, five
processes, no vite; defaults the backend to the `codesmith` that ran it —
`[desktop] codesmith_path` overrides). `--dev` runs the full dev stack
instead (steps 2–3; reuses a vite already serving on :1420, installs first
when node_modules is missing):

```sh
codesmith ui        # or: codes ui
codesmith ui --dev  # vite + debug shell
```

Both commands are single-instance — one run at a time across the two modes
(an advisory lock at `$CODESMITH_HOME/desktop/ui.lock`); a second launch
refuses instead of opening a second shell. The guard is the `ui` entry's
only: a bare `cargo run` below or the installed app is not covered, and two
shells still collide on the :1421 bridge port.

```sh
# 1. vendor — only after the upstream client moves. ui/public/plugins (the
#    staged bundles) is gitignored; `pnpm dev` and `pnpm build` re-stage it
#    and the boot graph on every run, so a fresh clone or a vendor refresh
#    cannot serve stale bundles (a missing bundle 404s at boot and its
#    plugins silently never activate — the approval card among them).
python3 desktop/scripts/vendor_client.py
# 2. frontend
cd desktop/ui && pnpm install && pnpm dev        # vite on :1420
# 3. desktop shell (bridge on :1421, spawns codesmith serve --http)
CODESMITH_DESKTOP_CODESMITH=<repo>/target/debug/codesmith \
  cargo run --manifest-path desktop/src-tauri/Cargo.toml
# 3b. the same shell with the built dist embedded — no vite (what
#     `codesmith ui` runs by default); `tauri/custom-protocol` is the switch
#     that makes Tauri embed frontendDist instead of loading devUrl
CODESMITH_DESKTOP_CODESMITH=<repo>/target/debug/codesmith \
  cargo run --release --manifest-path desktop/src-tauri/Cargo.toml --features tauri/custom-protocol
# release bundle (what preset=all looks for; desktop/scripts/install_app.sh
# builds it and installs /Applications/CodeSmith.app in one go). Run from
# desktop/: the tauri CLI locates src-tauri and the frontend from the cwd
# and takes no --manifest-path
cd desktop && cargo tauri build --bundles app
```

### Installed app (macOS)

`desktop/scripts/install_app.sh` builds the bundle (`cargo tauri build
--bundles app`: the `.app` alone, no DMG; `beforeBuildCommand` rebuilds
`desktop/ui/dist`, so the bundle embeds the current UI) and installs it as
`/Applications/CodeSmith.app` — the slot the CLI's preset `all` looks in —
by copying beside the installed app and renaming it into place. Open it from
Finder, Spotlight or the Dock like any app; `--no-build` reinstalls the
bundle already in `target/`. Requirements: `cargo install tauri-cli --locked`
once. The bundle is the shell and the UI only: the backend is whatever
`codesmith` resolves to at each launch, so a backend-only change needs just
`cargo build --release` and a relaunch (quit with Cmd+Q — the shell takes its
backend down with it); rerun the script for shell or UI changes.

A Finder/Dock launch is not a terminal launch, and the shell accounts for three
differences (`src-tauri/src/host/codesmith.rs`, `src-tauri/src/lib.rs`):

- launchd's PATH (`/usr/bin:/bin:/usr/sbin:/sbin`) has no `~/.cargo/bin`, so
  with no `CODESMITH_DESKTOP_CODESMITH` set the backend is looked up on PATH
  and then at `$CARGO_HOME/bin/codesmith` (default `~/.cargo/bin/codesmith`),
  where `cargo install` puts it — still fail-loud when neither has it;
- that environment would reach the backend and every shell command the agent
  runs (`-c`, not a login shell) — a PATH without cargo, node or homebrew,
  and none of what the rc files export (an API key a provider or a
  web-search tool reads) — so a process whose PATH is exactly launchd's reads
  the login shell's environment once (`$SHELL -ilc`, 3s deadline; the shell's
  own `PWD`, `OLDPWD`, `SHLVL`, `_` left out, nothing logged) and hands it to
  the backend. Terminal launches (`codes ui`, preset `all` from a shell)
  inherit the real environment and take neither path. Known limitation: best
  effort — a slow or broken rc leaves launchd's environment in place;
- its working directory is `/` (launchd's cwd), which is no directory to
  default anything to: the bridge takes the home directory as its cwd, so a
  terminal panel's shells, a new thread's workspace, the implicit default
  workspace and the client's `home` land there, as in any macOS app
  (`codes ui` keeps the directory it was run from).

The executable inside the bundle is `Contents/MacOS/codesmith-desktop` (the
cargo bin name; Finder, the Dock and Activity Monitor show CodeSmith). The
installed app takes no `ui.lock`: it still collides with a running `codes ui`
on the :1421 bridge port.

Env knobs: `CODESMITH_DESKTOP_CODESMITH` (backend binary),
`CODESMITH_DESKTOP_BRIDGE_PORT` (bridge port), `CODESMITH_DESKTOP_APP`
(where the CLI launches the app from). The browser-only preview
(`pnpm dev` without the shell) falls back to an offline stub transport with a
visible 离线演示模式 badge. The stub serves the settings namespaces —
`ui-settings-general`, `locale`, `ui-settings`, `permission`, `ui-theme`,
`ui-conversation`, `ui-chat` — with in-memory writes and the bridge's schemas,
so toggles, steppers and menu pickers work and survive closing Settings. It
also serves the permission catalog (labels follow the in-memory locale),
`session/events`, and an empty `@` file source, so those pages render without
the shell.

Logs: the shell and its bridge print to stderr — the `codesmith ui` terminal
in the dev stack — and every bridge diagnostic line (`codesmith desktop: …`)
also lands in `~/.codesmith/logs/desktop.log` (`CODESMITH_HOME` moves it;
`<pid> <RFC 3339 UTC time> <line>`, no rotation; `CODESMITH_FILE_LOG=off`
turns the file off). Panics, webview warnings and the backend child's own
stderr stay terminal-only; the backend keeps its own `codesmith.log`.

Tests: `cargo test --manifest-path desktop/src-tauri/Cargo.toml` — the mapper
(seq/revision invariants, frame shapes), the waterfall mappings, the journal
page contract, the stream mux's frame contract and origin gate, the
transport contract lane (`host::transport_tests`: the real router on an
ephemeral port driven by an HTTP/WebSocket client — health, CORS, the body
limit, the mux origin gate and close codes, the upload/readBytes routes, the
`$events` approval round trip over the real mux, jobs, queue,
steer/interrupt, the session/follow snapshot plus live split (journal records
on the follow stream, the running flag on `$events`), sub-agents, the
open-in-app fence, fork/search, schedule), and the real-backend main-path lane
(`host::backend_e2e`, `#[ignore]`-gated: build the backend first with
`cargo build --locked -p codesmith-cli`, then run with
`cargo test --locked --manifest-path desktop/src-tauri/Cargo.toml -- --ignored` — append
`--skip real_configured_model` to stay offline, because the one ignored test
that filter drops copies `~/.codesmith/config.toml` and spends a real model
turn. The lane spawns the real `serve --http` child against a scripted loopback
OpenAI-compatible model and drives chat settle/replay, both approval
outcomes, the queued-prompt/interrupt round, and the `/compact` command —
history compressed with the recent journal intact and replay identical
across a bridge restart).

## CLI integration

`--preset all` (or `preset = "all"`) replaces the REPL entry with the desktop
launch (`crates/cli/src/desktop.rs`): the app is looked up in
`[desktop] app_path` → `$CODESMITH_HOME/desktop/codesmith-desktop` → the
platform install location (`/Applications/CodeSmith.app/Contents/MacOS/codesmith-desktop`
on macOS); a missing app fails loud with build guidance;
`[desktop] enabled = false` opts out. The launched app receives
`CODESMITH_DESKTOP_CODESMITH` pointing at the launching binary.

## Known limitations

Known limitations of the current implementation:

- Vendored copies sync with upstream manually (`vendor_client.py` records the
  source commit); no live tracking.
- The RPC surface is a subset; unimplemented endpoints answer
  `gateway/method-unavailable` instead of pretending success. Session
  rename/fork/search, archive/unarchive, session pinning and the sidebar's
  manual order, the prompt queue, the skills catalog, the desktop settings
  document (theme, fonts, enter behavior, transcript view, language,
  developer tools, the new-session permission default), schedules over
  `/v1/automations`, the control projections, the plan page
  (`session/events` + the plan body injected into `exit_plan_mode`), the
  permission surfaces (`permissionPresets/catalog` over the thread mode), the
  `@` file source (`fileReferences/list`), the Workspace registry +
  directory picker (`workspace/create|rename|delete|insertBefore`,
  `directoryPicker/list|createDirectory|pick`), the open-in-app application
  catalog (`open-in-app/apps|open`), per-message and session feedback
  (`messageFeedback/list|put|delete`, `sessionFeedback/record`), the GoalBar
  (`goals/*` over `/v1/threads/{id}/goal`), workspace path open/reveal
  (`session/openWorkspacePath|canOpenWorkspacePath|workspacePathApplications`),
  and the local settings-document action (`settings/openSettingsDocument`)
  ARE bridged.
- A prompt sent while a turn runs parks on the runtime thread's queue
  (`POST /v1/threads/{id}/queue`): the queue dock renders it from the
  `inbox` projection (the runtime's `queue.updated` event, pushed live), and
  queued prompts start FIFO, one per turn, as soon as the running turn ends
  (an interrupt keeps the queue). `session/updateQueue` bridges the dock's
  three actions: edit (text-only; the edit now KEEPS the item's attachments —
  the vendored dock still disables Edit on attachment rows, its own gate),
  remove, and steer (pull the item into the running turn, attachments
  included). A queue that outlives a `serve` restart resumes as soon as a
  client watches the thread's event stream (the runtime loads the engine and
  drains — a watcher can answer the turn's approvals); nothing fires
  unattended at boot. A queued turn still takes the thread's defaults, not
  per-prompt overrides.
- The composer's attachment presentation is the vendored attachment plugin
  (`client-ui-attachment`): the draft attachment rail (thumbnails, file
  cards, retry, remove), the full-viewport drop overlay, and the message
  image galleries, over the bridged upload pipeline. The window opts out of
  Tauri's native drag-drop (`dragDropEnabled: false`): wry's handler claims
  every drag session on macOS — HTML5 drags that start inside the webview
  included — so under it the sidebar's row reordering never received
  `dragover`/`drop`. With it off, the overlay, the composer's drops, and
  the sidebar's Workspace/Session row drags all ride ordinary DOM drag
  events. Upload progress is
  structurally absent: the vendored upload runtime's custom-transport hook
  (which carries uploads to the bridge origin) drops the progress callback
  by contract — and loopback uploads settle in tens of milliseconds, so
  the bar would never visibly move.
- The jobs popover (`client-ui-jobs` + the job-controller remote) is bridged
  onto the runtime's background tasks: `job/list` serves the session's task
  roster as whole-set `rows` frames (2s poll while open), `job/follow`
  streams a task's timeline as the output ring (consecutive message deltas
  concatenate; every other entry is one log line — 1s poll, ending with the
  terminal `status` frame), and `job/kill` maps onto
  `POST /v1/tasks/{id}/cancel` (`requested` / `already-finished`;
  `job/not-found` for an unknown id). Status mapping: queued/running →
  running, completed, failed, canceled → killed. A task with no linked
  thread belongs to no session, so no roster lists it. `progress` is the
  latest `tool_progress` timeline entry (a shell checkpoint);
  `outputLimitBytes` has no runtime source and stays absent. The expanded
  panel renders the output as Markdown (the chat renderer's `MarkdownText`,
  applied through a `VENDOR_PATCHES` entry on `client-ui-jobs`): answer text
  becomes a document inside the same 288px scroll region, timeline log lines
  stay inline as plain paragraphs, and an empty output keeps the no-output
  note. A `VENDOR_PATCHES` behavior patch records the same change for the
  next vendor refresh.
- The changes-review tab and changed-files card (`client-ui-deliverables`)
  are served from the thread's durable tool items: `write_file` and
  `edit_file` return a unified diff as the call's result, and `apply_patch`
  returns a JSON summary whose requested hunks the bridge recovers from the
  call's own `patch` argument (one region per file header), so all three
  list with counts and a comparison; its whole-file `changes` form lists
  paths without a comparison (the runtime keeps no pre-written content to
  diff against). A failed or denied file call changed nothing and is not
  listed. The mapper announces each turn that settled a file change with a
  `workspace/changes` journal event (live and on replay). The bridge serves
  `/api/changes.summary|diff|open` (+ `/api/present.host|open`) on the page's
  behalf — the page's fetch hook carries page-relative `/api/…` routes to
  the bridge origin. Repeated edits to one path in a turn fold into one row
  (counts sum; the comparison is the last call's hunks — the runtime keeps
  per-call diffs, not turn-start/end snapshots). `changes.open` resolves a
  listed relative path against the session workspace and opens/reveals it in
  the OS file manager (404 when the file is gone, 204 on success); the
  summary and comparison routes answer `cache-control: no-store`.
  `present.open` (the declared-file opener) answers the client's
  `nativeUnavailable` — CodeSmith has no declared-file registry. The
  card/review tab's open/reveal control is a slot contributor
  (`deliverables.file.actions` / `deliverables.review.file.actions`) filled
  by the vendored `client-ui-open-in-app`: `session/canOpenWorkspacePath`
  answers true and `session/workspacePathApplications` an empty catalogue,
  so the control falls back to Reveal; `session/openWorkspacePath`
  canonicalizes the path and only admits a target inside the bridge cwd, a
  registered workspace, or an imported thread workspace. The filesystem root
  is never a root, whichever way it arrives — a shell started from `/`, or
  the implicit default workspace a missing registry seeds from that cwd: a
  root holding every path would fence nothing. The host also serves the
  open-in-app catalog and launch routes
  (`GET /open-in-app/apps`, `POST /open-in-app/open`): the catalog is the
  application ids the vendored control can label — the OS file manager
  (`finder` / `explorer` / `filemanager`) plus editors, IDEs, Git GUIs and
  terminals installed in their conventional locations (macOS the two
  `Applications` roots and the system Terminal; Linux/Windows PATH
  executables). Discovery resolves only launchers this host actually holds;
  launch appends the directory to the argv unless an argument carries the
  `{path}` token (`--cd={path}`, `--working-directory={path}`), runs the
  application detached with secret-looking environment variables scrubbed,
  watches the first moments for an immediate failure, and requires an
  existing absolute directory inside the same workspace fence. That is what
  enables the session header's “Open In…” control and the Workspace row's
  “Show in folder”. Icons ARE served on macOS: the vendored control's icon
  prefix is vendored as an absolute bridge URL (`<img>` loads bypass the
  transport's fetch hook, so a page-relative icon URL would 404 against the
  asset origin), and `GET /open-in-app/icon/<id>` answers the largest PNG
  entry of the bundle's icns — the principal `AppIcon.icns` first — as
  `image/png` with a day of cache and an mtime:size ETag (`If-None-Match`
  → 304; the route admits originless requests because an `<img>` load
  carries no Origin). Finder (no bundle), every Linux/Windows entry, and an
  icns holding only raw-ARGB entries answer 404, and the control renders
  its built-in fallback glyph; a bundle renamed or moved outside the
  conventional roots is not offered.
- Sidebar pins and the manual session order are desktop-shell state,
  persisted at `~/.codesmith/desktop/workspace.json` and never sent to the
  runtime: pinned sessions lead their section (most recently pinned
  first), manually ordered ones keep their relative order, and
  never-dragged sessions follow in runtime recency order. The host
  slash-command catalog carries `/compact` (bridged onto the runtime's
  manual compaction over `commands/execute`: an invocation must be
  argument- and attachment-free, the execute result only claims the
  runtime accepted the compaction — the compaction itself runs as an async
  turn and its transcript node carries the outcome, and a busy thread
  surfaces the runtime's conflict text as the command's error notice) plus
  the per-thread mode switches: `/mode <agent|plan|yolo|coordinator>`
  (argument demanded, misspellings fail loud with the valid spellings),
  `/plan [off|message]` and the `/yolo` shortcut, and `/permission
  <read-only|workspace-write|danger-full-access>` (argument demanded) — each a
  `PATCH /v1/threads/{id}` of the `mode` field whose next turn applies the
  mode's toolset and approval policy. `/plan <message>` enters plan and
  hands the message (and any composer attachments) to the running turn as a
  steer, or starts a turn when the session is idle — upstream plan-mode's
  own handler. `read-only` is plan's preset, so picking it enters plan;
  picking another preset is an explicit switch out of plan. The catalog also
  carries `/goal
  <objective> [budget: N]` and `/feedback <text>`, and the `/goal`, `/plan`,
  `/permission` and `/feedback` rows carry the vendored client's builtin
  definition ids (`@codesmith/command-goal`, `@codesmith/plan-mode`,
  `@codesmith/permission-presets`, `@codesmith/command-feedback`), so the
  client's localized spellings (`/目标`, `/计划`, `/权限`, `/反馈`) resolve
  to them. `/model` rides the vendored client's own contribution (a popup
  over `session/selectModel`, already bridged). With no model selected, the
  composer refuses plain submissions — one notice, draft kept — so the
  seat's 请选择模型 state cannot silently ride the provider default; slash
  commands stay exempt (that is how a model gets picked), and addressed
  subagent sessions expose no seat and never gate. The REPL's other slash
  commands are REPL-local and stay out of the catalog, so their
  "/"-prefixed lines fall through and submit as ordinary prompts.
- The Models settings page (`client-ui-settings-models`, bridged in
  `host::llm` / `host::credentials`): the bridge serves a settings namespace
  named exactly `llm-pi-ai` (the page's generic OpenAI-compatible editor
  keys its layout on that name — anything else renders a hint-only 'unknown'
  card). The value is `{providers: {<route>: {apiKeyEnv?, displayName?,
  api?, baseURL?, models: [...]}}}`, read from and written to config.toml
  (crates/config's `ProvidersToml` for the typed view, surgical `toml_edit`
  writes that preserve comments, unknown keys, and every other table): a
  route is a builtin provider slug or a `[[providers.custom]]` id;
  `apiKeyEnv` is the page's own `<ROUTE>_API_KEY` derivation (never
  persisted, recomputed on read; self-hosted runtimes sglang/vllm/ollama
  carry none, so their rows ask for no key, and a custom route carries it
  only when it actually has a credential — an inline `api_key` or a
  store/env secret — so a keyless gateway keeps the create card's
  provider-native-auth posture instead of showing the missing-key dot); a
  route's `models` are its rows in the backend's available-models catalog
  (`GET /v1/models/catalog`; a route with none shows config.toml's single
  `model` as its one row), and a `models` write is two writes — the whole
  list to `PUT /v1/models/catalog/{route}` after config.toml landed, the
  first row mirrored into `[providers.<route>]` as `id→model`,
  `name→display_model`, `contextWindow→context_window`, `input` naming
  `image→vision=true`. The schemastery envelope carries the
  `providers.<route>.api` protocol union the page probes — the four `CustomApi`
  protocols in picker order, `openai-completions` / `openai-responses` /
  `anthropic-messages` / `google-gemini`, stored as the entry's `api` (absent
  reads as `openai-completions`; the runtime builds the route's client from
  it, see the limitation note below) — while `models[].reasoningEfforts` is
  deliberately absent: CodeSmith configures no per-model reasoning levels,
  so the page hides that column instead of editing a field nothing reads.
  `llm/listConfigurableProviders` builds the directory from config (the 16
  builtins under `ProviderKind::display_name` — the `openai` route reads
  `OpenAI`, re-pointable at any OpenAI-compatible endpoint — plus custom
  entries, customs flagged `declared: true`; a builtin that is already
  configured is a row above the add card, not an addable entry),
  `llm/listProviders` comes from the runtime's `/v1/models`, and
  `llm/discoverModels` answers a named route from the runtime catalog or
  reqwest-GETs the protocol's listing with the key (the one the form just
  typed, else the route's stored credential): `{base_url}/models` with a
  Bearer for the two OpenAI dialects, `{base}/v1/models` with `x-api-key`
  for Anthropic, `{base}/v1beta/models` with `x-goog-api-key` for Gemini — a
  pasted version suffix is normalized away — reading `{data: […]}` or
  Gemini's `{models: […]}` (kept to `generateContent` models); its
  two-parameter remote packs its args object-keyed, so the draft rides
  under `request` — `{settingsNs, request: {provider?, baseURL?, apiKey?,
  api?}}`). `credentials/describe|set|unset` map onto the
  keyring (`crates/secrets`; a reference's slot is the lowercase
  `codesmith login` provider slug), describe answering only
  `{configured, source?, writable}` — never the value — and set/unset
  pushing a `credentials/record-updated` event frame; `source` is `file`
  for a store-supplied value (the vendored page's spelling for "saved by
  this page's credential provider", whichever backend holds it) and `env`
  for a process-environment hit. Describe also probes config.toml for the
  route's inline `api_key` (a custom entry's own key, or the root key where
  the runtime accepts it) and reports it `{configured: true, source:
  "file", writable: false}`: `source: "file"` selects the page's
  saved-credential copy (leave the field blank to use the saved key)
  instead of its env-var fallback text, which would be false for a
  config-file key; `writable: false` keeps the page from offering a
  removal its store write could not honour. It is the runtime's first key
  source, and this page can neither replace nor clear it. The namespace
  revision counter lives in `desktop/settings.json`; a stale
  `expectedRevision` is refused as `settings/conflict`. The page's built-in
  welcome notice reads a `ui-settings-general` namespace, now served too
  (its default is the
  current copy version — the notice stays hidden; an upstream bump shows it
  once and its own dismiss persists). Known limitations: a model row's
  `maxTokens` has no config home, so a write carrying one is refused rather
  than silently dropped (CodeSmith derives the output cap from the model's
  context window); the catalog write lands after the config.toml write, so
  a catalog refusal leaves the mirrored default in place; `/v1/models`
  lists a new row at once, but a running backend resolves `main_model`
  against a startup snapshot of the catalog — restart to pick one; and
  `llm/discoverModels` does not advertise a listed `max_tokens` for the
  same reason; an inline `[providers.<route>] api_key` reads as configured
  (green dot, saved-credential copy) but the page cannot replace or remove
  it, and the runtime keeps using it — a key typed on the page for that
  route lands in the store yet the config key still wins; a key saved on
  the Models page lands in the
  credential store and is live for the backend: `codesmith serve` resolves
  provider keys from config.toml, then the process environment, then the
  store (builtins by provider slot, the active custom route by its
  `[[providers.custom]]` id) when it constructs an engine — a key saved
  after the backend started applies on restart, and an environment key
  still shadows a page-saved one (the page's credential view probes its
  store before the environment, so that route still reads as saved — the
  env var is what the runtime sends); provider edits are load-time state
  for the runtime, so a running `codesmith serve` needs a restart; a
  hand-declared custom route is served by the backend its `api` names —
  `resolve_llm_client` builds it through `codesmith-providers::custom` when
  the registry holds no factory for the id, so no `providers.toml` entry is
  needed (an `anthropic-messages` route reports `provider_name` `anthropic`,
  its shaper's family, not its id; the Responses and Gemini dialects forward
  neither `thinking` nor `reasoning_effort` — Responses maps its own effort
  tiers onto `reasoning.effort`); the first-run onboarding
  dialog depends on a `llm-deepseek` namespace (not served) and never
  appears.
- Work-step display (Settings → General, `ui-chat.transcriptView`: `compact`,
  `standard`, `detailed`, `verbose`) defaults to `compact` for a document
  that never chose a tier: the bridge resolves the default in
  `host::settings`, and the vendored client adopts whatever it resolves. A
  saved tier is never displaced. Known limitations: until the first
  `settings/describe` answer arrives the client renders the vendored
  package's own pre-arrival default (`standard`) and then settles; and the
  vendored `conversation-nodes` README describes the upstream Host, which
  leaves the field absent, so its "Desktop uses `standard`" does not hold
  here.
- Work-step collapse timing (Settings → General, `ui-chat.collapseTiming`:
  `completion`, `next-input`) defaults to `next-input` for a document that
  never chose one, resolved the same way in `host::settings`: the latest
  exchange keeps its running presentation until the next message is sent. A
  saved timing is never displaced. Known limitation: until the first
  `settings/describe` answer arrives the client renders the vendored
  package's own pre-arrival default (`completion`) and then settles.
- The General settings document also serves `locale` (the Language row
  persists across reloads), `ui-settings` (developer tools; default on, which
  restores the Trajectory tab, the changed-files card and scripted HTML
  previews), the「Built-in browser (experimental)」Switch right after it (the
  `[features] browser` flag behind the headless-Chromium `browser` tool; its
  value comes through the preset center — `agentPresets/describe` — and a
  toggle writes the explicit key into config.toml via `agentPresets/apply`,
  so it applies after a restart, which the row says beside the switch), and
  `permission` (the new-session default below). The General
  page's own sub-surfaces are all live: appearance (light/dark/system plus
  the Catppuccin Mocha, Solarized Light and Ubuntu Dark color themes —
  alias-token tables in `theme-settings.ts` applied by the same presenter;
  the terminal's
  ANSI 16 colors stay xterm's defaults either way) and typography, the
  expanded font/code-font/terminal settings, work-step display and folding,
  transcript view, language, the shortcuts editor, busy-send behavior, and
  performance/usage detail. `settings/openSettingsDocument` creates the
  preference document when absent and opens `~/.codesmith/desktop/settings.json`
  in the OS default application (the settings header's document action). The
  upstream plugin/account settings sections remain absent: CodeSmith has no
  plugin system or hosted account, so those pages would have no backend. That
  is the final shape of this settings document — General, Models, Presets,
  shortcuts and the font/theme overrides are the whole scope; adding plugin
  or account pages needs an explicit product decision to also add those
  backends.
- The Presets settings section (`desktop/ui/src/preset-center-plugin.ts`,
  the fourth first-party plugin row) is the config center: tier cards for
  `simple`/`full`/`experiment` in tier order, then user/project presets (a
  config naming `all` highlights `full` — the alias has no card), the
  diy deviation banner with per-key reset, grouped dials with source badges
  (baseline / explicit / default; model dials by role — primary plans and
  reviews, secondary executes — while the legacy root `model` key stays in
  the read-only tree), the feature-flag matrix, and a read-only
  view of the remaining config.toml tree (unknown keys included, secrets
  masked). An unset dial shows what it means at runtime: the snapshot
  carries each key's `default` read off the engine's own constructors
  (`LspConfig::default()`, `SandboxRuntimeConfig::default()`, …), rendered
  as the highlighted enum option, the switch position or the input
  placeholder; where the runtime has no opinion the control says "not set".
  `agentPresets/describe|apply` forward to the runtime's
  `GET/POST /v1/presets[/apply]` (`crates/cli/src/preset_center.rs`); edits
  are surgical `toml_edit` writes validated by a whole-document `Config`
  round-trip, so the file never lands invalid and comments survive.
  Save-on-interact with optimistic rollback; `restartPending` flags edits
  the running serve process has not folded yet (they apply on the next
  launch). Providers render read-only here — the Models page owns that
  table. The vendored per-session roster (`agentPresets/list`) stays empty:
  CodeSmith selects launch presets, not a per-session agent composition.
- Plan mode is a full desktop surface (`client-ui-plan`): the composer plan
  chip reads the `plan` projection (`active` = thread mode `plan`), `/plan
  off` leaves the mode, and a submitted plan renders as a turn-tail card plus
  the right-sidebar plan tab. The runtime's `exit_plan_mode` has an empty
  argument schema and reads the plan file itself, so the bridge attaches the
  latest `write_plan_file` body as the call's `arguments.plan` both on replay
  and live (the live mapper is seeded from the replayed snapshot for a stream
  that joins mid-turn). The vendored card also needs a `# title` heading; a
  plan the model wrote without one gets `# Plan` prepended on the wire only
  (the plan file stays exactly as written). The runtime records an approved
  exit as a `status` item, not a tool item, so the bridge synthesizes the
  `exit_plan_mode` call from that item (its id is the plan's call id) — that
  is what feeds the card and the plan resource. Approving the call queues the
  thread-mode restore to the mode the session came from — the REPL's
  `plan_restore_mode` — which the bridge stashes whenever one of its own mode
  writes enters `plan`; a thread already in `plan` when the bridge first sees
  it (another host switched it, or a page re-approves after a bridge restart)
  has no stash and falls back to `agent`, the runtime default. The restore
  runs when the turn-end event arrives, because the runtime's own settlement
  save would overwrite a PATCH sent mid-turn. A runtime refusal leaves the
  switch to the plan chip. No implementation kickoff is submitted.
  Known limitations: there is no “request changes” review intent — the
  approval card stays allow/deny — and a plan-mode turn that never wrote a
  plan file submits no card.
- The permission surfaces (`client-ui-permission-presets`) map the vendored
  preset picker onto the thread mode through the general agent's three-preset table:
  `read-only` (thread mode `plan`), `workspace-write` (thread mode `agent`)
  and `danger-full-access` (CodeSmith's `yolo`, keeping the picker's explicit
  risk confirmation); `coordinator` reports `custom` and stays out of the
  catalog. `/permission <read-only|workspace-write|danger-full-access>` joins
  `/mode` in the host command catalog; a pick resolves to the mode the preset
  names and settles as the same thread-mode `PATCH` (the `permissions`
  projection follows it). Picking `read-only` enters plan; picking another
  preset is an explicit mode switch that leaves plan and drops the
  plan-return stash. The same PATCH carries
  `auto_approve` (on for `yolo`/`coordinator`, off otherwise): the runtime's
  prompt assembly requires that pairing, and leaving full access for plan
  mode must still ask before exiting it. A thread left by an older build in
  full-access mode without the flag is repaired when it is first followed or
  prompted. The picker localizes the built-in preset names itself (the
  catalog's `name` equals its `value`, and a name outside the built-in set is
  title-cased), so no `locale.preference` round trip is involved and a
  language switch applies on the next catalog fetch/reload. The General
  settings row's `permission.defaultPreset` lives in `desktop/settings.json`
  and defaults to `workspace-write`; `session/create` applies it to the new
  thread (legacy `agent`/`yolo`/`plan` values normalize to their preset,
  `coordinator` and any other unknown value fall back to `workspace-write`).
- The `@` menu (`client-ui-reference`) lists workspace files and directories
  over `fileReferences/list`: an empty query lists the root, a path query
  lists that directory, and a bare fragment searches a bounded (50k) workspace
  index with upstream's scoring. Hidden entries and the version-control/
  dependency/build directories are skipped, and symlinks are not followed. The
  index is cached per workspace and dropped when a turn settles. The
  `workingDirectory` projection (`thread.workspace`) lets file chips and file
  links resolve, and each `session/list` row carries its own thread's
  workspace as `cwd` — straight from the runtime's `/v1/threads/summary`
  row, which carries `workspace` beside the status fields (one loopback read
  per page), so a session left by an earlier run in another directory still
  opens the right files tree and resolves chips there.
  `sessionReferenceResolver/candidates` answers an empty list:
  CodeSmith has no cross-session context-injection feature, so the menu is
  file-only.
- The Workspace sidebar and the empty-state picker are real registry rows
  (`client-ui-workspace` + `client-ui-directory-picker-native`): the native
  OS chooser picks one host directory and `workspace/create` adopts it
  (absolute, existing, a directory; an already-registered path is
  idempotent). The vendored in-app browser package remains for its
  primitives — one absolute host directory level (`directoryPicker/list`:
  directories only, hidden rows included, breadcrumb ancestry, a 2,000-row
  name-sorted prefix with `truncated`) and one child directory
  (`createDirectory`) — but it is not composed, and that is final for this
  shell: booting it alongside the native picker would register a second
  occupant of the same directory-flow holes and open both dialogs.
  Registrations persist at
  `~/.codesmith/desktop/workspaces.json` (atomic rename; a corrupt file logs
  and degrades to the default workspace). The bridge cwd is the implicit
  default workspace (id `codesmith-default`); every other registration
  draws a fresh `ws_<16 hex>` id at `create` — never a digest of the path,
  because the vendored client forgets an id it has seen deleted and a
  re-adopted directory under its old id stayed invisible until a reload;
  `rename`, `delete`, `insertBefore`, and the per-workspace session order
  persist. The row's `...` menu also carries **Preferences** (right after
  Rename; `desktop/ui/src/workspace-preferences-plugin.ts`): a main model and
  a worker model for this workspace alone, each strict-dropdown from the model
  catalog or "follow the global config". The choice lives in the
  `workspace_models` table of `~/.codesmith/state.db` (which the CLI's
  `/space-main-model` / `/space-assistant-model` write too, and a deleted
  registration keeps), reached through the runtime's
  `GET/PUT /v1/workspace/models` — the bridge's `workspace/setModels` stores
  it and `workspace/models` reads it back; the runtime keeps one model per
  thread, so the bridge
  applies it — a session the workspace creates is born on it (`session/create`
  sends `model`/`worker_model`), and a change PATCHes every session the
  workspace groups onto it (an empty string restoring the global default), so
  existing sessions switch too; a per-session pick from the composer's model
  chip lasts until the workspace preference changes again. Unset fields follow
  the global config. Sessions group
  by the runtime thread's own `workspace` path, not by creation order:
  `session/create` accepts `{workspaceId}` (or `{cwd}`) and posts it to
  `/v1/threads`; a reused blank is returned only while it has no turns. A
  deleted workspace keeps its folder and session logs, and its sessions trail
  under the client's Ungrouped bucket. `directoryPicker/pick` opens the
  native OS folder chooser through Tauri's dialog plugin (cancellation is
  `null`; a bridge-only host answers `directory-picker/unavailable`). A
  cancelled chooser changes nothing; a picked directory is one
  `workspace/create` whose `replace` baseline reaches every open
  `workspace/follow` stream, which is the row the sidebar renders. The
  in-app browser package stays vendored for its `list`/`createDirectory`
  primitives but is not booted (see above).
- The GoalBar (`client-ui-goal`) is fed by the `goal` projection from three
  sources in strict priority order: the live engine state when the thread's
  engine is resident (`GET /v1/threads/{id}/goal` answers `loaded:true`);
  otherwise the latest completed `create_goal`/`update_goal` tool record in
  the thread journal when it is strictly newer than the command snapshot;
  otherwise the command snapshot a desktop `/goal` (or the bar's inline edit)
  persisted in `~/.codesmith/desktop/goals.json`. A read never loads an
  engine. The projection carries
  `{goal:{id, revision, objective, phase, blockedReason?, maxGoalRounds,
  tokenBudget?}, roundsStarted, createdAt, updatedAt}`; `complete` renders
  nothing and `blocked` carries the runtime's blocker text. `goals/get`
  returns the live `GoalView` plus `activation` (`armed` while active, else
  `disarmed`); `goals/edit|pause|resume|clear` POST the runtime action
  (loading the engine, which seeds active/completed goals from the journal)
  and push the refreshed projection. The runtime snapshot carries no goal id,
  so the bridge synthesizes a stable id from the creating tool item (else the
  session) and counts revisions. `goals.json` (keyed by that identity; atomic
  rename; a corrupt file logs and is never silently reset) holds the desktop
  pause/clear overlay and the command snapshot. A read presents the persisted
  stop over either fallback without loading an engine and re-applies it to an
  engine that is already loaded; a pre-prompt reconcile re-applies it before
  a freshly loaded engine can drive continuation rounds, and re-seeds an
  evicted engine with the command snapshot first (an idempotent `edit`; an
  unchanged objective keeps its rounds). A loaded read folds the observed
  phase/budget/blocker back into the snapshot, so a model `complete` or
  `blocked` survives the eviction (a different objective is another writer's
  goal and is left to the journal); a terminal snapshot and a persisted clear
  are never re-seeded. `pause`/`resume` issued against an evicted
  command-created goal re-seed it first, so the verb lands instead of
  answering "no goal". The bar itself does not create, but the host
  `/goal <objective> [budget: N]` command does (it POSTs the runtime's `edit`
  action directly, which creates a goal when none exists, keeps an unchanged
  objective's progress, and adopts the optional token budget parsed from the
  `budget: N` suffix — the same suffix the REPL accepts; it refuses to create
  a goal literally named pause/resume/clear, pointing at the bar instead).
  The journal/command precedence compares wall-clock `updated_ms`; an exact
  tie goes to the command snapshot (it was applied to the runtime after the
  journal item it ties with). Mutations enforce the client's compare-and-set
  (`ref {id, revision}`): a stale or absent ref answers `goal/stale-revision`
  or `gateway/arguments-invalid` — upstream's GOAL_STALE_REVISION guard — and
  because the synthesized revision is the journal item count plus the
  persisted overlay counter (the command snapshot rides that overlay), the
  ref also survives a bridge restart. Known limitations: a completion or
  block after the last loaded read and before the eviction is not observed,
  so the next prompt's reconcile can re-seed that goal as active; an engine
  loaded by a path that bypasses reconcile (a direct `goals/*` mutation, an
  external HTTP caller) starts empty for a command-created goal until the
  next prompt re-seeds it (the snapshot itself is not lost); a model goal
  recorded after `/goal` starts a new journal identity, so a bar holding the
  old ref fails its CAS; clock skew or a coarse journal item timestamp can
  invert a genuinely later item; a queued turn the runtime starts after an
  eviction without an intervening desktop prompt can outrun a pause for one
  turn. The client's optional `maxGoalRounds` edit is accepted only at the
  runtime's fixed cap (25); any other value is refused with `goal/rejected`
  rather than silently ignored.
- The global overview is a first-party main panel
  (`desktop/ui/src/overview-plugin.ts`, the fifth first-party plugin row): a
  sidebar launcher between the Workspace browser and Automations that lists
  every top-level session in three status columns — 待介入 (a pending
  approval, plan review or question, or a turn that stopped on an error),
  运行中 (an agent still working), 已结束 (everything else that has ever
  run, for three days after its last run) — each row opening its
  conversation through `uiWorkspace.openSession`, the same navigation the
  Workspace rows use. It issues no RPC of its own: the rows are the client's
  `sessions.list` catalog, and the status facts come from
  `uiSession.sessionStatus` (`running` and the pending interaction) — the
  source the Workspace rows' status dots already read, so a session awaits
  the user here exactly when its sidebar row says so. The error stop is the
  bridge's own: a prompted or followed session's turn that settles with the
  runtime's `error`/`failed` status pushes an `api-session/error` emit on
  `$events` with `(sessionId, turn.error)` — the inlet the client's session
  controller records as `lastAgentError` — and the page files the session
  under 待介入, the text as its tooltip, until the session runs again (the
  failed ids stay in page memory, not localStorage: the Session object's copy
  lands only on a materialized Session and dies with its binding; every
  `$events` connect replays the failures the bridge process still holds into
  the page, so the marks live as long as the bridge). The same failure text rides the turn's `turn/end` reason
  as the client's `LlmFailure` (`reason.error`), so the conversation's
  turn-error row ("This turn failed") renders it live and on replay. An
  ended row's「…」menu offers「不再呈现」: the
  dismissal records the row's `updatedAt` watermark under
  `cds.overview.dismissed.v1` in localStorage (client-store's persist) and
  the row leaves the overview until the session runs again — a dismissed
  session observed running or awaiting input drops its record while the app
  is open, and one that ran while the app was closed returns because its
  watermark moved. Blank (never-run), archived and subagent child sessions
  are not listed, and neither is an ended session older than three days.
  Known limitations: an error stop reaches the page only through the bridge's
  readers (a prompted session's watcher, a follow) or the `$events` replay of
  what they saw — a turn that fails outside them (a pure-CLI session) lists as
  ended until a follow replays its record, and an app restart forgets every
  mark the control baseline's reads do not re-seed in time; the ended column
  is cleared one row at a time; a session
  renamed or pinned while dismissed stays hidden (its watermark tracks
  prompts only); the columns stack below a 1100px center.
- The coordinator ticket board is a first-party header action
  (`desktop/ui/src/ticket-board-plugin.ts`, its own first-party boot row) fed
  by the `agentTeam` projection from the runtime's durable coordinator ticket
  store (`<workspace>/.codesmith/state/tickets.v1.json`, written by
  `crates/cli/src/coordinator/tickets.rs`). It mirrors the upstream client's
  shared-task panel: a compact trigger with per-state counts, a read-only
  popover, and one expanded detail (the ticket's full objective and worker
  name) at a time. The mapping is the runtime board's own: a `ready` report
  is a completed task; `blocked`/`failed` or an open question is a pending
  task with the panel's warning glyph (`ready:false`); any other open ticket
  is in progress; an ended `completed` ticket stays completed. Reading the
  file never loads an engine, so the board survives eviction; a followed
  session re-reads it every 2s and pushes a changed `agentTeam` value, so a
  `progress` report that never wakes the coordinator still appears. The
  board stays a separate header action from the subagent catalog: it is a
  durable work board, not a conversation index, and the vendored catalog
  vocabulary has no ticket/failure state to carry it. Known limitations: a stopped, failed or
  dropped ticket is hidden (the shared-task vocabulary has no failure
  state); the board follows the durable tickets rather than the thread
  mode, so leaving coordinator still shows the tickets a session already
  created; the 2s poll is the live tail; the store writes atomically
  (tmp+rename) but best-effort, so a failed write leaves the board at its
  last durable record until the next successful write; a corrupt or
  unreadable store yields no board rather than an error row.
- Subagent child sessions are durable runtime threads
  (`origin = "subagent"`, id = agent id) written by the engine's
  `ChildSessionJournal` provider
  (`crates/agent-runtime/src/child_journal.rs`,
  `crates/cli/src/runtime_threads/subagent_journal.rs`): one child run is
  one turn with user/assistant/tool-call items plus an append-only JSONL
  stream for approval/usage/completion events. The parent transcript still
  receives only the completion card. `GET /v1/threads/{id}/subagents` serves
  the direct-child catalog, `POST /v1/subagents/{id}/input` maps to the
  existing `agent_send_input` steer seam, and `POST /v1/subagents/{id}/cancel`
  maps to the manager's cancel. The bridge projects
  `subagentCatalog`/`subagentTiming` (and the child's own `subagent` identity)
  from those records, accepts the vendored client's subagent address on
  `session/follow`/`session/page`, and dispatches `subagents/prompt` /
  `subagents/interruptByUser` onto those routes. The first-party header
  catalog (`desktop/ui/src/subagent-catalog-plugin.ts`) opens a child through
  `uiWorkspace.openSession(address)`; the vendored input gate keeps a
  one-shot composer read-only and refuses the child-session cancel route,
  while a continuable background child routes through `subagents/prompt`. The child breadcrumb gets a back control to
  the immediate parent (`conversation.session.header.lineage`), so the
  catalog is not a one-way door. The crumb text itself is the session id — a
  `VENDOR_PATCHES` entry on `client-ui-conversation` swaps the vendored
  `displayTitle` (durable title, else the project basename) for the id, so
  the header names the thread the logs do; the sidebar row and the
  rename/archive prompts keep the title. It stays a separate header action
  from the ticket board (see above), and uses the vendored primitives and
  icons — no second React and no upstream brand assets. Child threads are filtered from
  `session/list`; the catalog is the only top-level entry point. Replacement
  semantics: restart marks a running child `interrupted` and keeps its
  transcript; there is no resume. Known limitations: assistant text is
  recorded per settled model response, not per stream delta (a mid-step
  reconnect sees the last completed step); a forked child's journal starts
  at its assignment, not the inherited parent prefix; parallel calls of the
  same tool name settle results in start order; `subagents/prompt`'s
  `queue` delivery is accepted as a steer at the child's next step (a child
  session is one continuous run, not a turn queue); continuation needs the
  parent engine loaded (an evicted parent answers delivery-unavailable);
  a parent turn's cancel reaches foreground/one-shot children, while a
  background child owns a detached token by design and stops only through
  `subagents/interruptByUser`/`agent_close` (or restart recovery);
  script-authored `spawn_child` children carry no manager identity and stay
  out of the catalog, and out-of-process `[subagents] external_provider`
  children have no local transcript to catalog; child events are UI/replay only and never enter a
  parent model request.
- The document-preview and changed-file open controls
  (`client-ui-open-in-app` + `client-ui-file-actions`) are bridged over the
  existing workspace-files surface: `session/canOpenWorkspacePath` answers
  true, `session/workspacePathApplications` answers an empty catalog (this
  desktop registers no per-path application handlers, so the controls fall
  back to Reveal), and `session/openWorkspacePath` opens or reveals a path
  after canonicalizing it and requiring it to lie inside the bridge cwd, a
  registered workspace, or an imported thread's workspace (a symlinked
  escape reads `workspace-file/outside-workspace`; a missing path reads
  `workspace-file/not-found`). File Actions' Download and Copy image use
  `workspaceFiles/readBytes` and the browser clipboard; Save as stays hidden
  (it needs a native save dialog this shell does not compose), and
  `present.open` remains `nativeUnavailable`. The session header's
  “Open In…” control and the Workspace row's “Show in folder” launch an
  installed application (the file manager first) through the host
  open-in-app catalog; the per-path `workspacePathApplications` catalogue is
  still empty, so the file/document controls render their reveal action
  rather than an application menu.
- Per-message feedback and the `/feedback` dialog
  (`client-ui-message-feedback`) are backed by a desktop-local
  compare-and-set sidecar at `~/.codesmith/desktop/feedback.json`.
  `messageFeedback/list|put|delete` validate the persisted session and that
  the target is a finalized assistant item, enforce the UUID `ifVersion`
  check, the upstream 8,192-byte note cap, and the fixed category vocabulary;
  `sessionFeedback/record` appends a session-level remark. The Like/Dislike
  controls and the dialog update from each mutation's reply, and `/feedback
  <text>` joins the host command catalog with the `@codesmith/command-feedback`
  definition id (so the client's localized `/反馈` alias resolves); the
  vendored plugin decorates that one host row's bare invocation with its
  dialog — it does not register a second menu contribution. The dialog copy
  says feedback is stored locally (the upstream text claimed the conversation
  log was uploaded; this shell uploads nothing). Known limitations: the
  vendored surface has no live event hook, so there are no cross-client
  feedback pushes (the CAS reply reconciles a client that lost a race, and a
  reload re-reads the sidecar); removing a session log leaves its feedback
  rows behind. The CAS list/put/delete contract is covered end to end against
  a fake runtime (`host::tests::feedback_dispatch_enforces_the_sidecar_contract`).
- Message quotes are the vendored `message-quotes` plugin: selecting
  transcript text opens the quote action, the composer inserts a blockquote
  draft node, and sent user text renders quoted lines as plain blockquotes.
  The model receives ordinary Markdown — no quote metadata or content index
  is recorded. The surface is client-only; the bridge serves no extra RPC.
- Control projections also carry `todos` (the latest successful whole-list
  `todo`/`checklist_write` call, pushed live on the tool's `item.started`;
  single-item `todo_add`/`todo_update`/`checklist_add`/`checklist_update`
  calls fold their resulting snapshot from the result metadata),
  `plan`, `permissions`, `workingDirectory`, `goal` (the followed session's
  snapshot and live goal updates; the sidebar's control baseline omits it so
  it never reads another session's goal), and `turnOutline` (every started
  turn's seq plus bounded prompt/response previews). `session/projections`
  serves the same value set as a one-shot baseline for the vendored
  controller's blank-session restore and reconnect paths; the follow
  snapshot and `session/control` frames remain the live carriers.
  `contextBreakdown` and
  `userQuestions` stay absent: the runtime records no per-request
  system/tools/message composition, and question requests carry no tool-call
  id or cancel route.
- The sidebar terminal tabs (`client-ui-sidebar-terminal` over the
  `terminal/*` remote, `host::terminal`) are real user shells the bridge
  itself spawns: `terminal/create` opens a PTY (`portable-pty`) in the
  session's workspace with the scrubbed environment (`TERM=xterm-256color`,
  `CODESMITH_SESSION_ID`; secret-looking variables dropped) — up to 8
  terminals per session, closed identities never come back, and repeated
  closes succeed. `terminal/shells` probes upstream's candidate list with
  the environment default first; `terminal/environment` reports the session
  directory plus the mirrored limits (500×200, 64 KiB per input command,
  2 MiB per follower queue, 1000 rows of history). `terminal/attach` is the
  one duplex stream: input rides the mux uplink (write/resize commands
  numbered from 1 per attachment, acked in order), input control belongs to
  the newest attachment alone (a demoted attachment acks `read-only`, a
  post-exit one `not-running`), and every attachment opens with a
  whole-screen snapshot — a vt100 emulator mirrors the PTY and serializes
  the visible screen as replayable escape codes (upstream's headless-xterm
  role), with the host's own stripped-text line ring above it for the
  history vt100's viewport cannot walk. Output sequences are contiguous
  from the snapshot; a follower whose queue passes 2 MiB fails its stream
  and reconnecting re-snapshots (upstream's recovery model).
  `terminal/retain` acknowledges the window hold (this host reclaims
  nothing unattended). `terminal/close` TERMs the shell's process group,
  escalates to KILL after the grace, waits the drain, and finishes the
  followers' streams. These are the user's terminals, not the model's —
  `allow_shell` (the model's shell tool) does not gate them. Known
  limitations: terminals die with the bridge process (upstream's host
  process dies the same way); the history ring is stripped text (no colors
  past the visible screen, and it may duplicate lines still visible);
  `attach` carries no `inputWindow` (the mux uplink inbox is frame-counted,
  not byte-counted — the wire types omit the field for such carriers);
  `shellPath` accepts any existing executable, not only discovered shells
  (this host has no sandboxed subprocess provider; the page-origin gate is
  the boundary); a grandchild holding the PTY open past the shell's death
  loses its output stream at the drain timeout, not its life.
- Upstream-only concepts are not simulated: accounts/balance and the account
  settings section (`account/*` answer the signed-out shape or null), the
  plugin manager/market and the settings plugin inventory (the Cordis/JS
  plugin system has no CodeSmith equivalent), per-session agent presets
  (`agentPresets/list` answers an empty roster; CodeSmith selects
  configuration presets at launch — the launch-preset config center is the
  Presets section above — not an agent composition per session),
  sidebar browser tabs (no user-visible browser session; the terminal tabs
  ARE bridged — see their bullet), and plugin entry customization. Their
  plugins stay out of the boot roster or answer
  empty states. The workflow-run panel IS fed: the runtime journals the
  `workflow` tool's lifecycle as `workflow.*` thread events (the
  `WorkflowRunRecorder` seam — live, every outcome) and the successful
  run's durable record on the tool item's `metadata.workflow_run` (replay);
  the mapper folds both onto the vendored client's `tool-workflow/*` node
  family (run header, per-member rows with synthetic inert child ids, stop
  reason). Known limitations: a FAILED run's node is live-only (its error
  item settles without metadata, so a reload drops it); a reconnect
  mid-run shows the node only after the run settles (events before the
  detail's cursor are not replayed); nested runs (a sub-agent's own
  workflow) record nothing. (The jobs popover, the attachment
  presentation, the changes-review tab, the sidebar files/preview tabs, the
  sidebar terminal tabs, the plan page, the permission surfaces, the `@`
  file source, the Workspace picker/registry, the GoalBar, the coordinator
  ticket board, the subagent child-session catalog, the open/reveal/file
  actions, and the per-message feedback surface ARE bridged — see their
  bullets.)
- The sidebar files tree and document preview
  (`client-ui-sidebar-files` + `client-ui-sidebar-documentpreview` over the
  `workspaceFiles` remote, `host::files`) read the session's workspace
  directly: `workspaceFileScope` resolves the root from the thread record,
  `list` serves one directory's children (workspace-path vocabulary,
  lexically confined to the root), `read` serves line pages of text files,
  `stat` the freshness token (`mtime:size`), and `changes` is a 1s stat
  poll pushing upstream's `ready`/`change` frames. `readBytes` answers
  multipart/form-data — the envelope carries a top-level attachments
  manifest while its value holds `data: null`, and the bytes ride as a
  binary file part (a `filename` is required so the Fetch parser keeps
  them as bytes rather than UTF-8 text), which the page's carrier plants
  (the client's strict codec only accepts a real `Uint8Array`). Renderers
  are the vendored pure-web ones (markdown, code, text, image, PDF,
  Excel/CSV); the OFFICE renderer's conversion RPC (`officeToPdf/render`)
  shells out to a local LibreOffice `soffice` (PATH, the macOS bundle, or
  `CODESMITH_DESKTOP_SOFFICE`) under an isolated per-conversion profile —
  the source stages through the workspace fence with version re-checks
  (`source-changed`), the PDF is validated (`%PDF-`/`%%EOF`, size caps) and
  answers through the same multipart bytes attachment `readBytes` uses, and
  an absent engine answers the wire's `unavailable` reason so the panel
  renders its localized unavailable state instead of pretending
  (`officeToPdf/generation` is a per-process UUID; no bridge-side result
  cache — the client caches by generation+version). Reads refuse a
  final-component
  symlink (upstream's own gate). `readBytes` resolves a `baseFile`-relative
  target from the base document's directory after locating the base inside
  the workspace (upstream stats the base first; this bridge then applies the
  same lexical fence to the joined target), so relative images and links in
  the preview open the intended file.
- Attachment upload IS bridged, end to end. The composer's uploads stage in
  the bridge (`fileUploads/upload`, and the raw-bytes
  `api/session/uploadFileBinary` route, carried to the bridge origin by the
  page's `__CODESMITH_FILE_UPLOAD__` hook), and `session/prompt` resolves
  the staged receipts into the runtime turn API's inline `attachments[]`.
  Images reach the model as native image blocks (magic-verified, dimensions
  parsed from the header); other files fold into the message through the
  REPL's own intake (inline text, or a durable store-path reference the
  model reads on demand). Settled messages keep their thumbnails/chips (the
  runtime records each attachment on the user item; `session/attachment`
  serves the bytes back from the durable store, so history renders across
  restarts). Finder/desktop drops into the composer are ordinary HTML5
  drops: a webview `File` carries no host path, so every dropped file
  (image or not) enters the upload pipeline and a dropped folder is refused
  with a notice — there is no `@path` citation, because the host-path
  bridge needed the native drag-drop that broke row dragging. Limits and
  gaps: 10MB per file, 8 per message, 16 MiB of files
  per message in total (an over-budget message is refused at send time with
  a business error naming the budget), audio/video refused (at attach time,
  with a business error); receipts are in-memory —
  a desktop restart drops staged-not-yet-sent uploads, which must be
  attached again; no upload progress
  bar; no EXIF orientation or image normalization (bytes travel untouched);
  a dropped image past the caps is handled like any other oversized
  attachment; a drop needs an open, idle composer; the paperclip picker
  and a real paste stay path-less and upload as before.
- Schedules: automations accept exactly two RRULE shapes (`FREQ=HOURLY` with
  INTERVAL/BYDAY, `FREQ=WEEKLY` with BYDAY/BYHOUR/BYMINUTE, evaluated in the
  machine's local zone). The task page's daily/weekly/whole-hour/cron shapes
  compile into them; one-shot timings, sub-hour intervals, foreign time
  zones, and other cron shapes fail loud at create/edit instead of silently
  rescheduling. The task page sends `expectedUpdatedAt` with each save; the
  bridge compares it with the stored `updated_at` and answers
  `schedule_conflict` on a mismatch (the runtime PATCH takes no revision, so
  the check is compare-then-PATCH; a write landing between the two can still
  win). "Ask the model" task creation opens a session, but the model
  has no schedule-registration tool — use the manual form.
- Tool-call output deltas are not streamed — the vendored cards don't
  consume live output either (a running card shows its shimmer and settles
  from `tool/result`), so this matches the upstream interaction. Tool names
  are normalized to the vendored cards' vocabulary at the wire (`exec_shell`
  → bash card, `read_file` → read card, …); the runtime record keeps
  CodeSmith's real names. Tool items record their arguments in additive
  `metadata.arguments` (preserved when the result's own metadata replaces
  it), so replayed tool calls render their arguments; a replay with no
  recorded arguments falls back to `{}` (foreign HTTP clients' turns from
  before the field existed). `toolResults/watch` (the trajectory inspector's
  on-demand lookup) answers the settled `tool/result` wire event for a seq,
  statelessly from a thread-record replay — a seq nothing maps to answers
  `{available:false}` and parks.
- Token accounting is bridged end to end. The runtime reports usage per TURN;
  the final agent item's completion payload carries it (the runtime defers
  that emission to the turn's end so the usage is known — a mid-turn settle
  emits before the next engine event, preserving journal order), and the
  mapper attaches the client's usage sample to that item's
  `assistant/message` (`inputTokens` = the uncached share,
  `cacheReadTokens` = the hit share, `totalTokens` = input + output), with
  the seat's real (provider, model) as the message source — the client's
  turn fold aggregates samples into the per-turn pill, live and on replay
  (replay stamps the turn's `turns[].usage` on its last settled agent
  message). The `sessionStats` and `tokenUsage` projections (the composer's
  activity and usage pills) fold from the durable records: turns, steps,
  LLM/tool wall time, decode tokens; TTFT is not separable from durable
  records, so the projection reports none and decode time uses the full
  agent-item spans (a conservative speed). The context meter's denominator
  rides `contextWindow` in the `contextPressure` projection, from
  `GET /v1/models`'s per-model `context_window` estimate (absent when the
  runtime can't estimate one — the meter then stays hidden); CodeSmith
  reports no cache-write bucket, so that row never appears.
- The activity pill's live agent-concurrency reading rides the `agentActivity`
  projection: `running` = the main agent while its turn is open plus the
  running sub-agents of `GET /v1/threads/{id}/subagents` (`status == running`,
  the child journal's record — the REPL status line's 🤖 count),
  `subagents` the sub-agent share alone. The bridge re-reads the catalog and
  pushes the projection where the REPL re-reads its count: `turn.started`,
  `agent.spawned` / `agent.completed`, a settled `agent_*` tool call
  (`agent_cancel` moves the record without an event of its own), the turn's
  settle (the whole control projection refreshes there), and the follow
  baseline on every (re)connect; a background child that outlives the turn
  keeps counting. The pill shows the reading while anything runs (Compact and
  Detailed alike) and nothing at rest. Known limitation: the catalog is the
  durable journal, so a child whose process died mid-turn reads `running`
  until the restart marks it interrupted. `called` is the whole direct-child
  catalog — every sub-agent the session ever invoked, terminal ones included —
  and the pill prints it beside the live reading ("{count} subagent calls" /
  "已调用 {count} 次子agent") while an agent runs or once `called > 0`. A
  sub-agent's own tool runs reach the parent only as `agent.progress` status
  text: the bridge mirrors each `running tool '<name>'` / `finished tool
  '<name>'` pair into a synthetic `subagent_call` tool row whose
  `description` reads `<child name> · <tool>` (the name from the delegation
  tool's result JSON, the agent id before that), live and on replay. The
  vendored Chat group header keeps its live reading visible in Compact when
  the running category is `subagents`, so a child's call stays attributed
  without un-hiding every tool detail.
- The usage pill's whole-log total and the context meter's prompt size read
  the saved session's per-turn usage ledger (`metadata.turn_usages` on
  `~/.codesmith/sessions/*.json`: one provider sample appended at every
  write-back — REPL, runtime, ACP — carried on the thread detail as
  `turn_usages`), because turns projected from the transcript carry no
  `usage` of their own; a thread with no session file yet (nothing written
  back) sums its runtime turns' usage instead. Known limitations: turns
  completed before the ledger existed contribute nothing (the session kept
  only their combined `total_tokens`), and a turn whose session write-back
  failed is not counted either (its usage never reaches the ledger).
- User questions have no HTTP cancel route, so an unanswered question
  waterfall waits for the runtime's own deadline; question requests carry no
  tool call id, so the composer card renders without the countdown claim.
- The `$events` waterfall follows the upstream gateway contract: each stream
  gets its own `clientId`, still-pending requests are re-delivered to a newly
  connected stream, and a late or duplicate `$events/result` is an idempotent
  no-op (`delivered:false`, runtime 404 included). A delivered decision is
  followed by the request's cancel frame — that frame is what retires the
  answering card on every connected client. A waterfall pushes on its first
  registration only: the follow stream and the background watcher both read
  the runtime's event tail, and a second push would double-dispatch the
  client's waterfall chain (an approval card that survives its own decision
  until a second click). Detection does not depend
  on a client following the session: every prompt arms a per-session
  background watcher on the thread event stream that surfaces approvals and
  questions on its own, and a turn the queue starts re-arms it. Both the
  watcher and the follow loop hand every envelope to one session-level
  reducer (`host::session_state`): it derives the `api-session/status` flip,
  the row's `api-session/activity` stamp and `api-session/error` once per
  turn boundary — an envelope whose thread `seq` the session already took is
  dropped — and refreshes the control projections a boundary moved (the
  title at a start, the context pressure at a settlement; unchanged values
  reach no stream). So a turn that ends while no client follows the session
  still leaves the global overview's 运行中 column instead of staying there
  until the session is opened, and a followed session's second reader emits
  nothing. A newly opened `$events` sink is then replayed what the bridge
  derived while no sink was open: the `running` flag of a session the bridge
  saw run, the stamp, and the failure of a session not running now. The
  reducer is bridge-process memory: a turn that ends while no reader is
  attached stays running in it until a later list or detail read corrects
  it, and a restart re-seeds it only from the first reads. A prompt that
  predates the watcher (foreign HTTP clients, pre-restart turns) still needs
  a follow stream to be surfaced live.
- Desktop sessions follow the same shell rule as every host — the thread's
  mode decides, there is no config key: an `agent` session has the shell, and
  a command the sandbox confines to the workspace runs without an approval
  card, and so does an ordinary workspace file write under the `workspace-write`
  preset (`write_file`/`edit_file`), as in the REPL. Approval cards come from a
  write to a path outside the workspace, under `.git/` or in the agent control
  plane, the RLM kernel and any command the sandbox does not confine. The
  runtime composes the card's request in the thread's language (the tag its
  first user message was classified as); the buttons — 拒绝 / 允许一次 /
  始终允许 — follow the UI language. 始终允许 is the REPL's `[a]`: the host
  answers `allow` with `remember: true` and the runtime remembers the call's
  family for the process; the plan gate (`exit_plan_mode`) offers no
  remember-key, as in the REPL. A thread stored by an earlier build keeps its
  recorded `allow_shell` until its mode is patched.
- Streams ride one WebSocket per client at `/api/remote.mux` (the vendored
  mux client's protocol; unary calls stay HTTP POSTs, as upstream's do), so a
  client holds one bridge connection however many streams it opens — the
  former fetch+NDJSON carrier pinned a connection per stream, filled
  Chromium's six-per-host pool, and stalled reloads. WebSockets bypass CORS,
  so the upgrade admits only the page origins (an originless local client is
  admitted, like the HTTP routes). Uplink items route to the open stream
  (the sidebar terminal's attach is the one reader; a stream whose handler
  drops its uplink receiver swallows the items, upstream's unread inbox) and
  a full uplink inbox fails its stream (`gateway/uplink-overflow`). The mux
  sends no ping heartbeat (loopback: a vanished page
  closes its socket, which aborts every stream it carried).
- The composer's optimistic copy retires on the echoed `source.rpcId` (the
  client sends `requestId`). The runtime records the id on the queued item
  and on the settled user item (`metadata.rpc_id`), so the match is by
  identity: a queue steer or remove cannot shift it onto another message,
  and every client that follows the session sees the same stamp.
- The composer's model seat resolves from the session's `modelSelection`
  projection plus the shared catalog: an empty session opens its journal at
  cursor −1 (0-based seqs), projections ride a process-wide seq clock (the
  runtime journals no event for a model switch), and control frames list
  `changes` as `{key, val}` entries. Switching models in the seat persists the
  thread model and pushes a live projection frame; a model id the catalog
  lacks keeps its own id and reads as not routable.
- Offline desktop E2E rides loopback providers: the scripted mock for
  protocol timing, and a real model for generation — Qwen2.5-1.5B-Instruct
  imported into ollama 0.23.2 from the local HF cache (`ollama create` over
  the safetensors dir plus a hand-written template that renders `.Tools`; the
  stock pulled `qwen2` template has no tools block, so its endpoint answers
  400 on every turn). Real-model chat turns verify end to end (prompt →
  stream → settle → replay, every replayed instant matching the durable
  record) under two standing constraints: codesmith's ~50k-token first turn
  overflows the 32k context every on-disk local model declares (ollama
  truncates head-first; the model still answers from the surviving tail), and
  ollama returns an imported model's `<tool_call>` blocks as plain content —
  no structured `tool_calls` — while rejecting `Qwen3ForCausalLM` at import,
  so a real-model tool round (a live approval card over a real tool call)
  stays unverified. The scripted mock closes that gap at the wire level: a
  "写文件" prompt makes it stream a structured `write_file` tool call, and the
  approval round is verified at both layers — the bridge protocol (the
  `$events` waterfall arrives, `$events/result` allow/deny reaches
  `/v1/approvals/{id}`, the journal carries both decisions, the allowed call
  writes the file and the denied one leaves it byte-identical) and the live
  UI (the approval card renders from the waterfall, 允许一次 executes the
  write and 拒绝 feeds the denial back, the card and the sidebar's pending
  badge retiring after either decision; 始终允许 posts the same allow with
  `remember: true`). Under the default `workspace-write`
  preset an in-workspace `write_file` now runs unprompted (see above), so
  reproducing that round takes a path outside the workspace.
- The rebrand rewrite is textual (see the audit note in `vendor_client.py`'s
  doc comment): a future upstream offset that depends on a brand string's
  length would not be caught by the script — `check_brand.py` catches the
  branding, review the offsets when bumping the upstream commit.
- Pixel parity with the upstream client is a manual, screenshot-based check
  (`desktop/screenshots/baseline/`), not automated. Our four baseline shots
  (empty/fixture × light/dark, 1200×800) are captured; the upstream comparison
  run is pending — the 2026-11-07 attempt was blocked by the Electron binary
  download, the unbuilt upstream host CLI, and this machine's redacted window
  capture (evidence in `desktop/screenshots/baseline/README.md`).

## Parity roadmap

The desktop converges on the upstream client's design: shared features are
upstream's, rebranded mechanically (the logo and product naming stay
CodeSmith). This table is the durable tracking surface for that convergence —
update it with every vendor bump and every landed slice; per-feature detail
lives in the bullets above.

| Surface | State | Next | Decision |
| --- | --- | --- | --- |
| Sidebar terminal tabs | bridged | — | landed |
| Message quotes | bridged (client-only `message-quotes` plugin) | — | landed |
| workflow-run panel | fed (runtime journal + mapper) | — | landed |
| Team board (coordinator tickets) | first-party header action over the durable ticket store (2s poll) | — | landed |
| Subagent child-session views | bridged (durable child threads + first-party header catalog; `ui-subagent` itself stays unvendored) | — | landed |
| Plugin manager / market | not simulated | map onto CodeSmith extensions + Rhai mods | **needs product decision** |
| Agent presets | not simulated | map onto launch presets | **needs product decision** |
| Office document preview | bridged over a local `soffice` | — | landed |
| open-in-app icons | macOS icns → PNG served | Linux/Windows keep the glyph | landed |
| goal durable CAS | landed (mutation ref guard + command snapshot across eviction/restart) | — | landed |
| upload progress | won't fix (structural) | the vendored upload runtime's transport hook drops the progress callback by contract, and loopback uploads settle in milliseconds — the bar would never visibly move (see the attachment bullet) | won't fix |
| pixel-parity baseline | our four shots captured (`desktop/screenshots/baseline/`); the upstream comparison is deferred | unblock: drive one matching fixture scenario through the upstream built-dist web scaffold (headless CDP — the 2026-11-07 Electron and window-capture blockers do not apply to that path) | deferred |
| Auto-update · welcome · tray | none | desktop-shell slices (Tauri updater and friends) | later, optional |
| Account / platform · sidebar browser tabs | not simulated | — | will not bridge (upstream brand infrastructure; Electron's nested webview has no wry equivalent) |
| Vendor refresh | pinned `8bd07339`; the local checkout has moved past it | re-run the vendor pipeline from a worktree at the pin and repair wire drift | standing mechanism |
