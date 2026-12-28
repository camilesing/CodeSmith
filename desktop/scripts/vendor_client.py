#!/usr/bin/env python3
"""Vendor the upstream client closure into desktop/ui/vendor, rebranded.

Copies each closure package's package.json + lib/ (prebuilt by the upstream
`pnpm run build:lib:client`) + src/ + assets/ + locale/ from a local upstream
checkout, applies the exact-string VENDOR_PATCHES (product copy) to the
upstream bytes, then the mechanical REWRITES table (package scope, globals,
env names, CSS/DOM prefixes, prose) to every vendored text file, and syncs
the result into the output tree (stale files are pruned). Records the source
commit, the rewrite table and per-file hashes in VENDOR.json; re-running
against an unchanged checkout writes nothing (idempotent).

Usage:
  python3 desktop/scripts/vendor_client.py \
      [--upstream /Users/xinyiqi/Dev/TypeScript/deepseek-harness]

The checkout must be at the commit recorded as `source_commit` in
`ui/vendor/VENDOR.json` (a `git worktree` at the pin) and already built
(`pnpm run build:lib:host && pnpm run build:lib:client`) — this script never
builds upstream code, it only copies artifacts. Building from a moved
checkout silently changes the shared client; check `git -C <checkout>
rev-parse HEAD` first.

Known limitations: the rewrite is textual. It stays coherent because every
rule is applied to every vendored text file in one pass (an identifier shared
across bundles — a module-table specifier, a CSS variable, a global — is
renamed everywhere at once), and the lowercase prefix keeps its length
(`dsh` -> `cds`), so hard-coded offsets such as `key.slice(21)` after
`'dsh.sidebar-right.v1.'` stay valid. The length-changing rules (scope,
globals, prose) were audited for numeric offsets at the recorded commit; a
new upstream offset that depends on a brand string's length would not be
caught by this script. Binary files and LICENSE texts are copied verbatim.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from collections import Counter
from pathlib import Path

UPSTREAM_SCOPE = "@deepseek-ai/"
VENDOR_SCOPE = "@codesmith/"

# Seed libraries the boot kernel's static module table imports through the
# shell bundle (packages/client/web/src/seed.ts getStaticModules) — declared
# upstream as devDependencies, so the closure needs them as explicit roots.
SEED_LIBRARY_ENTRIES = [
    "@deepseek-ai/dsh-client-store",
    "@deepseek-ai/dsh-client-ui-slots",
    "@deepseek-ai/dsh-client-ui-primitives",
    "@deepseek-ai/dsh-client-ui-dockkit",
]

# Required client entries (packages/client/web/src/boot-client.ts
# `requiredClientEntryNames`) plus the boot kernel app entry.
REQUIRED_ENTRIES = [
    "@deepseek-ai/dsh-client-web",  # boot kernel: static-modules seed + AppWebEntry
    "@deepseek-ai/dsh-client-modules",
    "@deepseek-ai/dsh-api-session-controller",
    "@deepseek-ai/dsh-client-ui-renderer",
    "@deepseek-ai/dsh-client-ui-layout",
    "@deepseek-ai/dsh-client-ui-session",
    "@deepseek-ai/dsh-client-ui-chat",
    "@deepseek-ai/dsh-client-ui-sidebar",
]

# CodeSmith-chosen additions: upstream UI whose interaction CodeSmith's
# runtime API can drive (approvals, user questions, tool rows, model
# selection, skills, secret masking, workflow runs, the settings shell, the
# shortcuts reference, the trajectory view, the schedule page over
# /v1/automations, the attachment presentation — the composer's attachment
# rail and drop overlay, over the bridged upload pipeline — the jobs popover
# over /v1/tasks, the changes-review tab over the runtime's per-call
# file-tool diffs, the sidebar files tree + document preview over the
# session workspace, the Models settings page over config.toml
# providers + the keyring, the plan chip/cards/preview over the runtime's
# plan-mode tools, the permission surfaces over the thread mode, the `@` file
# reference source over the session workspace, the goal strip over the
# runtime's durable goal tool calls + live goal control, the workspace
# directory browser over the host filesystem + per-thread workspace (the
# in-app browser package remains vendored for its list/create primitives,
# while the composed flow is the native OS chooser), the file
# open/reveal/save actions over the session workspace, the per-message
# Like/Dislike + `/feedback` dialog over the bridge's desktop-local feedback
# sidecar, and the sidebar terminal tabs over the bridge's own PTYs).
# Upstream pages with no CodeSmith equivalent (plugins, account, agent
# presets, sidebar browser tabs, subagent child sessions) stay unvendored so
# they never appear.
EXTRA_UI_ENTRIES = [
    "@deepseek-ai/dsh-client-ui-approval",
    "@deepseek-ai/dsh-client-ui-user-questions",
    "@deepseek-ai/dsh-client-ui-tool",
    "@deepseek-ai/dsh-client-ui-model-selection",
    "@deepseek-ai/dsh-client-ui-skill",
    "@deepseek-ai/dsh-client-ui-secret-mask",
    "@deepseek-ai/dsh-client-ui-workflow-run",
    "@deepseek-ai/dsh-client-ui-settings-general",
    "@deepseek-ai/dsh-client-ui-settings-models",
    "@deepseek-ai/dsh-client-ui-shortcuts",
    "@deepseek-ai/dsh-client-ui-trajectory",
    "@deepseek-ai/dsh-client-ui-schedule",
    "@deepseek-ai/dsh-client-ui-attachment",
    "@deepseek-ai/dsh-client-ui-jobs",
    "@deepseek-ai/dsh-api-job-controller",
    "@deepseek-ai/dsh-client-ui-deliverables",
    "@deepseek-ai/dsh-client-ui-sidebar-files",
    "@deepseek-ai/dsh-client-ui-sidebar-documentpreview",
    "@deepseek-ai/dsh-api-workspace-files",
    "@deepseek-ai/dsh-client-ui-plan",
    "@deepseek-ai/dsh-client-ui-permission-presets",
    "@deepseek-ai/dsh-client-ui-reference",
    "@deepseek-ai/dsh-client-ui-goal",
    "@deepseek-ai/dsh-client-ui-directory-picker-browse",
    "@deepseek-ai/dsh-client-ui-file-actions",
    "@deepseek-ai/dsh-client-ui-open-in-app",
    "@deepseek-ai/dsh-client-ui-message-feedback",
    "@deepseek-ai/dsh-client-ui-directory-picker-native",
    "@deepseek-ai/dsh-client-ui-sidebar-terminal",
    # Selected-text quotation and blockquote rendering: the interaction and
    # the presentation are client-only (quotes travel as ordinary Markdown).
    "@deepseek-ai/dsh-message-quotes",
]

# Scan roots for scoped packages inside the upstream checkout. The
# message-quotes package lives outside the `packages/client` tree, so its own
# directory is a root — never all of `packages/session`, whose host-side
# session-format/persistence packages would otherwise enter the closure the
# moment a client bundle names one of them.
SCAN_ROOTS = ("packages/client", "packages/api", "packages/typert", "packages/util",
              "packages/session/message-quotes", "vendor")

# Per-package payload directories/files copied (tests excluded). READMEs are
# upstream docs, not runtime or license material, so they are not vendored.
COPY_NAMES = ("package.json", "lib", "src", "assets", "locale", "LICENSE", "LICENSE.md")

# Kept byte-for-byte: license texts must not be rewritten.
VERBATIM_NAMES = ("LICENSE", "LICENSE.md")

# Suffixes the rewrite table applies to; every other file is copied verbatim.
TEXT_SUFFIXES = {".js", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts", ".json", ".css",
                 ".html", ".svg", ".md", ".txt", ".yaml", ".yml"}

# Trailing sourceMappingURL comment on a built bundle. `.map` files are never
# vendored (collect_files skips them), so the trailer would dangle — vite's
# dev transform logs an ENOENT for every served module that carries one.
SOURCEMAP_TRAILER = re.compile(rb"//[#@] sourceMappingURL=\S+\s*\Z")

# npm publish metadata pointing at the upstream repository; provenance lives
# in VENDOR.json instead.
PUBLISH_FIELDS = ("repository", "publishConfig", "homepage", "bugs")

# Brand patches applied to the upstream bytes before the rewrite table (both
# the source and the built bundle): CodeSmith product copy replaces upstream
# strings. A missing occurrence fails loud so an upstream rename cannot
# silently revert the patch.
VENDOR_PATCHES: list[dict[str, str]] = [
    {
        "package": "@deepseek-ai/dsh-client-ui-conversation",
        "files": ["src/client/locales.ts", "lib/client.js"],
        "find": "探索未至之境",
        "replace": "开启新的探索",
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-conversation",
        "files": ["src/client/locales.ts", "lib/client.js"],
        "find": "可能是其他正在运行的 DSH 导致的（如其他 dsh web、桌面端），请退出其他正在运行的 DSH 后重试",
        "replace": "可能是其他正在运行的 CodeSmith 导致的（如其他桌面端），请退出后重试",
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-conversation",
        "files": ["src/client/locales.ts", "lib/client.js"],
        "find": "possibly by another running DSH instance (such as dsh web or the desktop app). Quit other running DSH instances and try again",
        "replace": "possibly by another running CodeSmith instance (such as the desktop app). Quit other running CodeSmith instances and try again",
    },
    {
        "package": "@deepseek-ai/dsh-client-locale",
        "files": ["src/locales/zh.ts", "lib/client.js"],
        "find": "DSH 本地构建",
        "replace": "CodeSmith",
    },
    {
        "package": "@deepseek-ai/dsh-client-locale",
        "files": ["src/locales/en.ts", "lib/client.js"],
        "find": "DSH Local Build",
        "replace": "CodeSmith",
    },
    {
        "package": "@deepseek-ai/dsh-client-web",
        "files": ["src/boot-page.ts"],
        "find": "css.wordmark, 'HARNESS'",
        "replace": "css.wordmark, 'CodeSmith'",
    },
    {
        "package": "@deepseek-ai/dsh-client-web",
        "files": ["lib/index.js"],
        "find": 'css.wordmark, "HARNESS"',
        "replace": 'css.wordmark, "CodeSmith"',
    },
    # The local-build version displays (sidebar brand badge, Settings →
    # General current-version row) bake upstream's own build stamp into the
    # bundles. CodeSmith's desktop entry sets `__CODESMITH_CLIENT_VERSION__`
    # (the workspace version, baked by vite.config.ts) before boot, and these
    # reads pick it up, so the badge shows the CLI version. The sidebar badge
    # further suffixes the first 8 chars of `__CODESMITH_CLIENT_COMMIT_HASH__`
    # — the running backend's build commit, which transport.ts publishes from
    # the bridge's `/api/runtime.info` at boot (upstream's own commit read was
    # a build-time env; a vite-baked hash would name the UI build, not the
    # backend). The lib finds anchor on the stamped literals of the pinned
    # upstream build; a rebuild changes the stamp and fails loud here (update
    # the literals then).
    {
        "package": "@deepseek-ai/dsh-client-ui-sidebar",
        "files": ["src/client/SidebarRoot.tsx"],
        "find": "const version = process.env.DSH_CLIENT_VERSION",
        "replace": "const version = (globalThis as { __CODESMITH_CLIENT_VERSION__?: string }).__CODESMITH_CLIENT_VERSION__",
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-sidebar",
        "files": ["src/client/SidebarRoot.tsx"],
        "find": "const commit = process.env.DSH_CLIENT_COMMIT_HASH",
        "replace": "const commit = (globalThis as { __CODESMITH_CLIENT_COMMIT_HASH__?: string }).__CODESMITH_CLIENT_COMMIT_HASH__?.slice(0, 8)",
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-sidebar",
        "files": ["lib/client.js"],
        "find": 'return `0.2.2-alpha.3-8bd0733` + ({}.DSH_CLIENT_GIT_DIRTY === "true" ? "-dirty" : "");',
        "replace": (
            "const commit = globalThis.__CODESMITH_CLIENT_COMMIT_HASH__;\n"
            "\t\t\treturn globalThis.__CODESMITH_CLIENT_VERSION__ + (commit === void 0 ? \"\" : `-${commit.slice(0, 8)}`);"
        ),
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-settings-general",
        "files": ["src/client/CurrentVersionRow.tsx"],
        "find": "const version = process.env.DSH_CLIENT_VERSION",
        "replace": "const version = (globalThis as { __CODESMITH_CLIENT_VERSION__?: string }).__CODESMITH_CLIENT_VERSION__",
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-settings-general",
        "files": ["lib/client.js"],
        "find": '{ version: "0.2.2-alpha.3" }',
        "replace": "{ version: globalThis.__CODESMITH_CLIENT_VERSION__ }",
    },
    # The open-in-app control renders the application icon as an `<img>`,
    # whose load bypasses the transport's fetch hook — a page-relative icon
    # URL 404s against the asset origin. Point it at the bridge (loopback is
    # mixed-content-exempt; a refused load still falls back to the glyph).
    {
        "package": "@deepseek-ai/dsh-client-ui-open-in-app",
        "files": ["lib/client.js", "lib/client.browser.js"],
        "find": '"/open-in-app/icon".slice(1)',
        "replace": (
            "`http://127.0.0.1:${globalThis.__CODESMITH_BRIDGE_PORT__ ?? 1421}"
            "/open-in-app/icon`"
        ),
    },
    # CodeSmith: the composer's plan chip duplicates the permission selector.
    # The read-only preset IS plan mode on the host (thread mode `plan`), so
    # the selector already shows that state and switching it is the exit; the
    # chip rendered only inside that same state and added a second control
    # for it. Drop its seat registration; the chat cards and the sidebar
    # preview are untouched.
    {
        "package": "@deepseek-ai/dsh-client-ui-plan",
        "files": ["src/client/index.ts"],
        "find": "import { PlanChip } from './PlanModeControl.tsx'\n",
        "replace": "",
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-plan",
        "files": ["src/client/index.ts"],
        "find": (
            "\n  ctx.slots.inject('conversation.input.plan', () => ctx.slots.register({\n"
            "    name: 'conversation.input.plan',\n"
            "    locale: NS,\n"
            "    inject: (sessionId: SessionId): PlanChipInjected => ({\n"
            "      // Failure strings stay English (error-surface policy: not localized).\n"
            "      exitPlanMode: async () => {\n"
            "        const result = await ctx.remote.commands.execute(sessionId, '/plan off', [])\n"
            "        if (!result.ok) return `${result.error.message} (${result.error.code})`\n"
            "        if (result.value === undefined) return 'unknown command: /plan off'\n"
            "        return null\n"
            "      },\n"
            "    }),\n"
            "  }, PlanChip))"
        ),
        "replace": "",
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-plan",
        "files": ["lib/client.js"],
        "find": (
            "\n\t\t\tctx.slots.inject(\"conversation.input.plan\", () => ctx.slots.register({\n"
            "\t\t\t\tname: \"conversation.input.plan\",\n"
            "\t\t\t\tlocale: NS,\n"
            "\t\t\t\tinject: (sessionId) => ({ exitPlanMode: async () => {\n"
            "\t\t\t\t\tconst result = await ctx.remote.commands.execute(sessionId, \"/plan off\", []);\n"
            "\t\t\t\t\tif (!result.ok) return `${result.error.message} (${result.error.code})`;\n"
            "\t\t\t\t\tif (result.value === void 0) return \"unknown command: /plan off\";\n"
            "\t\t\t\t\treturn null;\n"
            "\t\t\t\t} })\n"
            "\t\t\t}, PlanChip));"
        ),
        "replace": "",
    },
    # CodeSmith: the composer refuses plain submissions while the session has
    # no model selected — upstream lets the send ride the provider's default,
    # but CodeSmith providers are BYOK and the seat already reads 请选择模型.
    # The shell consults a hub-supplied notice callback: the hub reads the
    # same modelSelection projection its analytics snapshot reads and exempts
    # addressed subagent sessions (they expose no seat). A refusal keeps the
    # draft and shows one composer notice; slash commands stay free — that is
    # how a model gets picked.
    {
        "package": "@deepseek-ai/dsh-client-ui-conversation",
        "files": ["src/client/input/facade.ts"],
        "find": "  /** Current localized quote removal copy. */\n  quoteRemoveLabel?: () => string\n",
        "replace": (
            "  /** Current localized quote removal copy. */\n"
            "  quoteRemoveLabel?: () => string\n"
            "  /**\n"
            "   * Localized refusal copy for a plain submission while the session has no\n"
            "   * model selected; undefined when submission may proceed (selection set\n"
            "   * or a seat-less subagent session). Optional: absent keeps the upstream\n"
            "   * behavior — the send rides the provider default.\n"
            "   */\n"
            "  modelRequiredNotice?: (() => string | undefined) | undefined\n"
        ),
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-conversation",
        "files": ["src/client/input/facade.ts"],
        "find": (
            "    if (before.phase === 'claimed' && this.attachmentIds.length > 0 && before.claim?.attachments !== true) {\n"
            "      this.notify('error', this.deps.commandAttachments.unsupportedNotice(before.claim?.token ?? before.draft))\n"
            "      return\n"
            "    }\n"
        ),
        "replace": (
            "    if (before.phase === 'claimed' && this.attachmentIds.length > 0 && before.claim?.attachments !== true) {\n"
            "      this.notify('error', this.deps.commandAttachments.unsupportedNotice(before.claim?.token ?? before.draft))\n"
            "      return\n"
            "    }\n"
            "    // A plain submission without a selected model would silently ride the\n"
            "    // provider default; refuse it with one notice and keep the draft.\n"
            "    if (before.phase === 'plain' && (before.draft.trim() !== '' || this.attachmentIds.length > 0)) {\n"
            "      const modelRequired = this.deps.modelRequiredNotice?.()\n"
            "      if (modelRequired !== undefined) {\n"
            "        this.notify('error', modelRequired)\n"
            "        return\n"
            "      }\n"
            "    }\n"
        ),
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-conversation",
        "files": ["src/client/input/hub.ts"],
        "find": "      defaultSink: (text, attachmentIds, mode, signal, accept) => this.sink(session, text, attachmentIds, mode, signal, accept),\n",
        "replace": (
            "      defaultSink: (text, attachmentIds, mode, signal, accept) => this.sink(session, text, attachmentIds, mode, signal, accept),\n"
            "      // The same projection the analytics snapshot reads; addressed subagent\n"
            "      // sessions expose no model seat, so their submissions never gate.\n"
            "      modelRequiredNotice: () => {\n"
            "        if (this.sessions().subagentAddress(session.sessionId) !== undefined) return undefined\n"
            "        const model = session.projections.faceOf('modelSelection').getSnapshot() as ModelSelectionProjection | undefined\n"
            "        const selection = model?.next ?? model?.lastUsed\n"
            "        return selection == null ? this.t('model.required') : undefined\n"
            "      },\n"
        ),
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-conversation",
        "files": ["lib/client.js"],
        "find": "\t\t\t\tif (before.phase === \"claimed\" && this.attachmentIds.length > 0 && before.claim?.attachments !== true) {\n\t\t\t\t\tthis.notify(\"error\", this.deps.commandAttachments.unsupportedNotice(before.claim?.token ?? before.draft));\n\t\t\t\t\treturn;\n\t\t\t\t}\n",
        "replace": (
            "\t\t\t\tif (before.phase === \"claimed\" && this.attachmentIds.length > 0 && before.claim?.attachments !== true) {\n"
            "\t\t\t\t\tthis.notify(\"error\", this.deps.commandAttachments.unsupportedNotice(before.claim?.token ?? before.draft));\n"
            "\t\t\t\t\treturn;\n"
            "\t\t\t\t}\n"
            "\t\t\t\tif (before.phase === \"plain\" && (before.draft.trim() !== \"\" || this.attachmentIds.length > 0)) {\n"
            "\t\t\t\t\tconst modelRequired = this.deps.modelRequiredNotice?.();\n"
            "\t\t\t\t\tif (modelRequired !== void 0) {\n"
            "\t\t\t\t\t\tthis.notify(\"error\", modelRequired);\n"
            "\t\t\t\t\t\treturn;\n"
            "\t\t\t\t\t}\n"
            "\t\t\t\t}\n"
        ),
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-conversation",
        "files": ["lib/client.js"],
        "find": "\t\t\t\t\tcommandAttachments: {\n",
        "replace": (
            "\t\t\t\t\tmodelRequiredNotice: () => {\n"
            "\t\t\t\t\t\tif (this.sessions().subagentAddress(session.sessionId) !== void 0) return void 0;\n"
            "\t\t\t\t\t\tconst model = session.projections.faceOf(\"modelSelection\").getSnapshot();\n"
            "\t\t\t\t\t\tconst selection = model?.next ?? model?.lastUsed;\n"
            "\t\t\t\t\t\treturn selection == null ? this.t(\"model.required\") : void 0;\n"
            "\t\t\t\t\t},\n"
            "\t\t\t\t\tcommandAttachments: {\n"
        ),
    },
    # CodeSmith: the approval card offers a third answer, 始终允许, wired to
    # the runtime's remember flag — which scopes it to the call's family for
    # the rest of the process (the REPL's [a]). Upstream leaves the slot in
    # the card but no caller passes it. The plan gate gets no remember-key, as
    # in the REPL's legend. The desktop host maps the outcome to
    # POST /v1/approvals/{id} {decision: allow, remember: true}.
    {
        "package": "@deepseek-ai/dsh-client-ui-approval",
        "files": ["src/client/contract/slots.ts"],
        "find": "export type ApprovalDecision = 'allowed-once' | 'rejected'",
        "replace": "export type ApprovalDecision = 'allowed-once' | 'allowed-always' | 'rejected'",
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-approval",
        "files": ["lib/types/client/contract/slots.d.ts"],
        "find": "export type ApprovalDecision = 'allowed-once' | 'rejected';",
        "replace": "export type ApprovalDecision = 'allowed-once' | 'allowed-always' | 'rejected';",
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-approval",
        "files": ["src/client/ApprovalPanel.tsx"],
        "find": (
            " * Render the shared card using the tool approval's one-shot decision policy.\n"
            " * @param props Selector-matched request and standard Slot props.\n"
            " * @returns The approval composer takeover.\n"
            " */\n"
            "export function ApprovalPanel(props: ApprovalComposerProps) {\n"
            "  const approval = props.matched\n"
            "  const reason = approval.displayReason === undefined ? approval.reason : props.resolveReason(approval.displayReason)\n"
            "  return props.renderFactorySlot("
        ),
        "replace": (
            " * Render the shared card with the tool approval's decisions: allow once,\n"
            " * reject, and — outside the plan gate — allow always. The REPL offers no\n"
            " * remember-key at the plan gate either: a grant that outlived the plan it\n"
            " * answered would silence every revision of it.\n"
            " * @param props Selector-matched request and standard Slot props.\n"
            " * @returns The approval composer takeover.\n"
            " */\n"
            "export function ApprovalPanel(props: ApprovalComposerProps) {\n"
            "  const approval = props.matched\n"
            "  const reason = approval.displayReason === undefined ? approval.reason : props.resolveReason(approval.displayReason)\n"
            "  const onAlways = approval.toolName === 'exit_plan_mode' ? undefined : () => approval.answer('allowed-always')\n"
            "  return props.renderFactorySlot("
        ),
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-approval",
        "files": ["src/client/ApprovalPanel.tsx"],
        "find": "    onReject: () => approval.answer('rejected'),\n  })",
        "replace": (
            "    onReject: () => approval.answer('rejected'),\n"
            "    ...(onAlways === undefined ? {} : { onAlways }),\n"
            "  })"
        ),
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-approval",
        "files": ["lib/client.js"],
        "find": "\t\t\t\tonReject: () => approval.answer(\"rejected\")\n\t\t\t});",
        "replace": (
            "\t\t\t\tonReject: () => approval.answer(\"rejected\"),\n"
            "\t\t\t\t...onAlways === void 0 ? {} : { onAlways },\n"
            "\t\t\t});"
        ),
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-approval",
        "files": ["lib/client.js"],
        "find": (
            "\t\t\tconst reason = approval.displayReason === void 0 ? approval.reason : "
            "props.resolveReason(approval.displayReason);\n"
            "\t\t\treturn props.renderFactorySlot(\"conversation.approval.card\", {"
        ),
        "replace": (
            "\t\t\tconst reason = approval.displayReason === void 0 ? approval.reason : "
            "props.resolveReason(approval.displayReason);\n"
            "\t\t\tconst onAlways = approval.toolName === \"exit_plan_mode\" ? void 0 : "
            "() => approval.answer(\"allowed-always\");\n"
            "\t\t\treturn props.renderFactorySlot(\"conversation.approval.card\", {"
        ),
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-approval",
        "files": ["lib/client.js"],
        "find": "\t\t* Render the shared card using the tool approval's one-shot decision policy.\n",
        "replace": (
            "\t\t* Render the shared card with the tool approval's decisions: allow once,\n"
            "\t\t* reject, and — outside the plan gate — allow always. The REPL offers no\n"
            "\t\t* remember-key at the plan gate either: a grant that outlived the plan it\n"
            "\t\t* answered would silence every revision of it.\n"
        ),
    },
]

# The composer's model-required copy, per locale: the dictionary source uses
# single quotes, the built bundle double quotes, so each find is per file and
# anchors on the steering-failure line that locale already owns.
_MODEL_REQUIRED_COPY = [
    ("插话发送失败，请重试。", "请先选择模型"),
    ("Steering failed. Try again.", "Select a model first"),
    ("指示の変更に失敗しました。再試行してください。", "先にモデルを選択してください"),
    ("La dirección falló. Intentar otra vez.", "Selecciona primero un modelo"),
    ("La direction a échoué. Essayer à nouveau.", "Sélectionnez un modèle pour continuer"),
    ("Lenkung versagt. Versuchen Sie es erneut.", "Wähle zuerst ein Modell aus"),
    ("Рулевое управление не удалось. Попробуйте еще раз.", "Сначала выберите модель"),
    ("A direção falhou. Tente novamente.", "Selecione primeiro um modelo"),
]
VENDOR_PATCHES.extend(
    {
        "package": "@deepseek-ai/dsh-client-ui-conversation",
        "files": ["src/client/locales.ts"],
        "find": f"  'queue.steerFailed': '{steer}',\n",
        "replace": f"  'queue.steerFailed': '{steer}',\n  'model.required': '{copy}',\n",
    }
    for steer, copy in _MODEL_REQUIRED_COPY
)
VENDOR_PATCHES.extend(
    {
        "package": "@deepseek-ai/dsh-client-ui-conversation",
        "files": ["lib/client.js"],
        "find": f'\t\t\t"queue.steerFailed": "{steer}",\n',
        "replace": f'\t\t\t"queue.steerFailed": "{steer}",\n\t\t\t"model.required": "{copy}",\n',
    }
    for steer, copy in _MODEL_REQUIRED_COPY
)

# The composer model seat loads the shared catalog on mount. The projection
# already resolves a configured thread to its model, but the trigger's label
# reads the catalog's choices — without a load, every fresh session showed
# the 请选择模型 fallback until the menu was first opened.
VENDOR_PATCHES.extend(
    [
        {
            "package": "@deepseek-ai/dsh-client-ui-model-selection",
            "files": ["src/client/ModelSelect.tsx"],
            "find": (
                "  const reload = (): void => {\n"
                "    lastActionRef.current = 'load'\n"
                "    load()\n"
                "  }\n"
            ),
            "replace": (
                "  const reload = (): void => {\n"
                "    lastActionRef.current = 'load'\n"
                "    load()\n"
                "  }\n"
                "  // The trigger names the session's model from the shared catalog, so\n"
                "  // the seat loads it on mount: a fresh session reads its resolved\n"
                "  // model instead of the 请选择模型 fallback until the menu is first\n"
                "  // opened. Failures surface on the store; the menu's retry strip\n"
                "  // owns them.\n"
                "  useEffect(() => { load() }, [load])\n"
            ),
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-model-selection",
            "files": ["lib/client.js"],
            "find": (
                "\t\t\tconst reload = () => {\n"
                "\t\t\t\tlastActionRef.current = \"load\";\n"
                "\t\t\t\tload();\n"
                "\t\t\t};\n"
            ),
            "replace": (
                "\t\t\tconst reload = () => {\n"
                "\t\t\t\tlastActionRef.current = \"load\";\n"
                "\t\t\t\tload();\n"
                "\t\t\t};\n"
                "\t\t\t(0, react.useEffect)(() => {\n"
                "\t\t\t\tload();\n"
                "\t\t\t}, [load]);\n"
            ),
        },
    ]
)

# The upstream feedback dialog tells the human the submission includes the
# session log. CodeSmith stores feedback in a local sidecar and uploads
# nothing, so every locale's hint says so instead.
_FEEDBACK_HINTS = [
    (
        "填写详情以帮助我们改进体验，提交内容会包括当前对话的日志",
        "填写详情以帮助我们改进体验；反馈只保存在本机，不会上传。",
    ),
    (
        "Add details to help us improve. Your submission will include the current conversation log.",
        "Add details to help us improve. Feedback is stored locally and is not uploaded.",
    ),
    (
        "改善のため詳細を追加してください。現在の会話ログが送信内容に含まれます。",
        "改善のため詳細を追加してください。フィードバックはローカルに保存され、送信されません。",
    ),
    (
        "Añade detalles para ayudarnos a mejorar. Su envío incluirá el registro de conversación actual.",
        "Añade detalles para ayudarnos a mejorar. Los comentarios se guardan localmente y no se envían.",
    ),
    (
        "Ajoutez des détails pour nous aider à nous améliorer. Votre soumission inclura le journal de conversation actuel.",
        "Ajoutez des détails pour nous aider à nous améliorer. Les commentaires sont enregistrés localement et ne sont pas envoyés.",
    ),
    (
        "Fügen Sie Details hinzu, um uns bei der Verbesserung zu helfen. Ihre Einreichung enthält das aktuelle Gesprächsprotokoll.",
        "Fügen Sie Details hinzu, um uns bei der Verbesserung zu helfen. Feedback wird lokal gespeichert und nicht hochgeladen.",
    ),
    (
        "Добавьте детали, чтобы помочь нам стать лучше. Ваше сообщение будет включать текущий журнал разговоров.",
        "Добавьте детали, чтобы помочь нам стать лучше. Отзыв сохраняется локально и не передаётся.",
    ),
    (
        "Adicione detalhes para nos ajudar a melhorar. Seu envio incluirá o registro da conversa atual.",
        "Adicione detalhes para nos ajudar a melhorar. O feedback é armazenado localmente e não é enviado.",
    ),
]
VENDOR_PATCHES.extend(
    {
        "package": "@deepseek-ai/dsh-client-ui-message-feedback",
        "files": ["src/client/locales.ts", "lib/client.js"],
        "find": find,
        "replace": replace,
    }
    for find, replace in _FEEDBACK_HINTS
)

# Background-task panel: a CodeSmith task's answer text is Markdown, so the
# expanded job panel renders it as a document (MarkdownText) instead of
# terminal lines. Timeline log lines stay inline as plain paragraphs and an
# empty output keeps the no-output note. Entries are per file because the find
# strings differ between the TS source and the built bundle; brand-bearing
# tokens are written in the upstream vocabulary so the rewriter lands on the
# committed vendored text.
VENDOR_PATCHES.extend(
    [
        {
            "package": "@deepseek-ai/dsh-client-ui-jobs",
            "files": ["src/client/JobListAction.tsx"],
            "find": "  IconChevronDownOutlineRegular, IconLayersOutlineRegular, IconStopFillRegular, MenuSurface, StateDot, TerminalBlock, Tooltip,",
            "replace": "  IconChevronDownOutlineRegular, IconLayersOutlineRegular, IconStopFillRegular, MarkdownText, MenuSurface, StateDot, Tooltip,",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-jobs",
            "files": ["src/client/JobListAction.tsx"],
            "find": "  const labels = useMemo(() => terminalLabels(t), [t])",
            "replace": "  const labels = useMemo(() => terminalLabels(t), [t])\n"
            "  // The output renders as Markdown; reuse the terminal copy pair and keep the\n"
            "  // footnote heading empty (this namespace has no footnotes string).\n"
            "  const markdownLabels = useMemo(\n"
            "    () => ({ code: { copyLabel: t('terminal.copy'), copiedLabel: t('terminal.copied') }, footnotes: '' }),\n"
            "    [t],\n"
            "  )",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-jobs",
            "files": ["src/client/JobListAction.tsx"],
            "find": "            <TerminalBlock\n"
            "              command={job.label}\n"
            "              output={view.text}\n"
            "              running={live}\n"
            "              copyText={job.label}\n"
            "              // The row above the panel already carries the state dot.\n"
            "              runStateDot={false}\n"
            "              // The panel scrolls its output (a stylesheet height cap) instead\n"
            "              // of collapsing the middle.\n"
            "              maxLines={Number.POSITIVE_INFINITY}\n"
            "              labels={labels}\n"
            "            />",
            "replace": "            {/* The task's answer text is Markdown: it renders as a document in\n"
            "                the same 288px scroll region the terminal output used; timeline\n"
            "                log lines stay inline as plain text paragraphs. */}\n"
            "            {view.text === ''\n"
            "              ? <div className={css.notice}>{t('terminal.noOutput')}</div>\n"
            "              : (\n"
            "                <div style={{ maxHeight: 288, overflowY: 'auto' }}>\n"
            "                  <MarkdownText text={view.text} streaming={live} labels={markdownLabels} variant=\"compact\" />\n"
            "                </div>\n"
            "              )}",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-jobs",
            "files": ["lib/client.js"],
            "find": "\t\t\tconst labels = (0, react.useMemo)(() => terminalLabels(t), [t]);",
            "replace": "\t\t\tconst labels = (0, react.useMemo)(() => terminalLabels(t), [t]);\n"
            "\t\t\tconst markdownLabels = (0, react.useMemo)(() => ({\n"
            "\t\t\t\tcode: { copyLabel: t(\"terminal.copy\"), copiedLabel: t(\"terminal.copied\") },\n"
            "\t\t\t\tfootnotes: \"\"\n"
            "\t\t\t}), [t]);",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-jobs",
            "files": ["lib/client.js"],
            "find": "\t\t\t\t\t\t(0, react_jsx_runtime.jsx)(_deepseek_ai_dsh_client_ui_primitives.TerminalBlock, {\n"
            "\t\t\t\t\t\t\tcommand: job.label,\n"
            "\t\t\t\t\t\t\toutput: view.text,\n"
            "\t\t\t\t\t\t\trunning: live,\n"
            "\t\t\t\t\t\t\tcopyText: job.label,\n"
            "\t\t\t\t\t\t\trunStateDot: false,\n"
            "\t\t\t\t\t\t\tmaxLines: Number.POSITIVE_INFINITY,\n"
            "\t\t\t\t\t\t\tlabels\n"
            "\t\t\t\t\t\t})",
            "replace": "\t\t\t\t\t\tview.text === \"\" ? (0, react_jsx_runtime.jsx)(\"div\", {\n"
            "\t\t\t\t\t\t\tclassName: JobListAction_module_css_default.notice,\n"
            "\t\t\t\t\t\t\tchildren: t(\"terminal.noOutput\")\n"
            "\t\t\t\t\t\t}) : (0, react_jsx_runtime.jsx)(\"div\", {\n"
            "\t\t\t\t\t\t\tstyle: { maxHeight: 288, overflowY: \"auto\" },\n"
            "\t\t\t\t\t\t\tchildren: (0, react_jsx_runtime.jsx)(_deepseek_ai_dsh_client_ui_primitives.MarkdownText, {\n"
            "\t\t\t\t\t\t\t\ttext: view.text,\n"
            "\t\t\t\t\t\t\t\tstreaming: live,\n"
            "\t\t\t\t\t\t\t\tlabels: markdownLabels,\n"
            "\t\t\t\t\t\t\t\tvariant: \"compact\"\n"
            "\t\t\t\t\t\t\t})\n"
            "\t\t\t\t\t\t})",
        },
    ]
)

# CodeSmith desktop — the workspace browser's Workspace group order. Upstream
# orders the Workspace sections by the Host registry alone (drag writes it);
# the view-options menu only orders Sessions. The view store gains
# `workspaceOrderBy` ('manual' = registry order, the default every existing
# snapshot reads; 'recent' = each group by its latest Session, newest first,
# ties keeping the registry order and Ungrouped still trailing), the menu
# gains a "Project order" section over it, and the Workspace row drag — the
# manual-order gesture — is off under 'recent'. Entries are per file: the TS
# source and the built bundle differ in shape, and bundle tokens are written
# in the upstream vocabulary so the rewriter lands on the vendored text.
VENDOR_PATCHES.extend(
    [
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/tree.ts"],
            "find": "export type SessionOrderBy = 'manual' | 'updated'\n",
            "replace": "export type SessionOrderBy = 'manual' | 'updated'\n"
            "/** Workspace group order: the Host registry order (drag) or each group's latest Session, newest first. */\n"
            "export type WorkspaceOrderBy = 'manual' | 'recent'\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/tree.ts"],
            "find": "  /** Browser-local order for Sessions without a backing Workspace account. */\n"
            "  ungroupedOrder?: readonly string[]\n"
            "}\n",
            "replace": "  /** Browser-local order for Sessions without a backing Workspace account. */\n"
            "  ungroupedOrder?: readonly string[]\n"
            "  /** Workspace group order; absent reads as the Host registry order. */\n"
            "  workspaceOrderBy?: WorkspaceOrderBy\n"
            "}\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/tree.ts"],
            "find": " * recency before that order is initialized.\n"
            " */\n"
            "function groupByWorkspace(\n"
            "  list: SessionListState,\n"
            "  workspaces: readonly WorkspaceView[],\n"
            "  archived: ReadonlySet<SessionId>,\n"
            "  archivedFilter: ArchivedFilter,\n"
            "  ungroupedOrder: readonly string[] | undefined,\n"
            "): Group[] {\n",
            "replace": " * recency before that order is initialized. With `workspaceOrderBy` 'recent'\n"
            " * the Workspace groups list by each one's latest Session instead, the\n"
            " * Ungrouped bucket still trailing.\n"
            " */\n"
            "function groupByWorkspace(\n"
            "  list: SessionListState,\n"
            "  workspaces: readonly WorkspaceView[],\n"
            "  archived: ReadonlySet<SessionId>,\n"
            "  archivedFilter: ArchivedFilter,\n"
            "  ungroupedOrder: readonly string[] | undefined,\n"
            "  workspaceOrderBy: WorkspaceOrderBy | undefined,\n"
            "): Group[] {\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/tree.ts"],
            "find": "      orderedUngrouped(stray, ungroupedOrder, list.byId),\n"
            "    ))\n"
            "  }\n"
            "  return groups\n"
            "}\n",
            "replace": "      orderedUngrouped(stray, ungroupedOrder, list.byId),\n"
            "    ))\n"
            "  }\n"
            "  if (workspaceOrderBy === 'recent') {\n"
            "    // Newest Workspace first; every member Session counts, archived or\n"
            "    // filtered out. Ties keep the registry order (the sort is stable) and\n"
            "    // the Ungrouped bucket keeps trailing.\n"
            "    const lastUsed = new Map(workspaces.map((workspace) => [\n"
            "      workspace.workspaceId,\n"
            "      workspace.sessionIds.reduce((latest, id) => Math.max(latest, list.byId[id]?.updatedAt ?? 0), 0),\n"
            "    ]))\n"
            "    const recency = (group: Group): number => group.workspaceId === undefined ? -Infinity : lastUsed.get(group.workspaceId) ?? 0\n"
            "    groups.sort((a, b) => recency(b) - recency(a))\n"
            "  }\n"
            "  return groups\n"
            "}\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/tree.ts"],
            "find": " * @param view - local expansion arrays.\n"
            " * @returns group sections in render order.\n",
            "replace": " * @param view - local expansion arrays and the Workspace group order.\n"
            " * @returns group sections in render order.\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/tree.ts"],
            "find": "groupByWorkspace(list, workspaces, archived, rowState.archivedFilter, view.ungroupedOrder)) {\n",
            "replace": "groupByWorkspace(list, workspaces, archived, rowState.archivedFilter, view.ungroupedOrder, view.workspaceOrderBy)) {\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/stores.ts"],
            "find": "import { reconcileManualOrder, type ArchivedFilter, type SessionRowState } from './tree.ts'\n",
            "replace": "import { reconcileManualOrder, type ArchivedFilter, type SessionRowState, type WorkspaceOrderBy } from './tree.ts'\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/stores.ts"],
            "find": "  /** Archived-row visibility; omitted in pre-filter v5 snapshots and read as 'default'. */\n"
            "  archivedFilter?: ArchivedFilter\n"
            "}\n",
            "replace": "  /** Archived-row visibility; omitted in pre-filter v5 snapshots and read as 'default'. */\n"
            "  archivedFilter?: ArchivedFilter\n"
            "  /** Workspace group order: the Host registry order (drag) or each group's latest Session; omitted in older snapshots and read as 'manual'. */\n"
            "  workspaceOrderBy?: WorkspaceOrderBy\n"
            "}\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/stores.ts"],
            "find": "  ) => void\n"
            "  setGroupExpanded: (draft: WorkspaceViewState, key: string, expanded: boolean) => void\n",
            "replace": "  ) => void\n"
            "  setWorkspaceOrderBy: (draft: WorkspaceViewState, mode: WorkspaceOrderBy) => void\n"
            "  setGroupExpanded: (draft: WorkspaceViewState, key: string, expanded: boolean) => void\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/stores.ts"],
            "find": "      sessionOrderByAccount: {},\n"
            "      archivedFilter: 'default',\n"
            "    }),\n",
            "replace": "      sessionOrderByAccount: {},\n"
            "      archivedFilter: 'default',\n"
            "      workspaceOrderBy: 'manual',\n"
            "    }),\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/stores.ts"],
            "find": "        d.orderBy = mode\n"
            "      },\n"
            "      setGroupExpanded: (d, key: string, expanded: boolean) => { d.groupExpansion[key] = expanded },\n",
            "replace": "        d.orderBy = mode\n"
            "      },\n"
            "      setWorkspaceOrderBy: (d, mode: WorkspaceOrderBy) => { d.workspaceOrderBy = mode },\n"
            "      setGroupExpanded: (d, key: string, expanded: boolean) => { d.groupExpansion[key] = expanded },\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "import type { ArchivedFilter, GroupNode, SessionNode, SessionOrderBy, SessionRowState } from '../tree.ts'\n",
            "replace": "import type { ArchivedFilter, GroupNode, SessionNode, SessionOrderBy, SessionRowState, WorkspaceOrderBy } from '../tree.ts'\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "function ViewOptionsMenu({ groupBy, orderBy, archivedFilter, onGroupPick, onOrderPick, onArchivedFilterPick, t }: {\n"
            "  groupBy: SessionGroupBy\n"
            "  orderBy: SessionOrderBy\n"
            "  archivedFilter: ArchivedFilter\n"
            "  onGroupPick: (mode: SessionGroupBy) => void\n"
            "  onOrderPick: (mode: SessionOrderBy) => void\n"
            "  onArchivedFilterPick: (filter: ArchivedFilter) => void\n",
            "replace": "function ViewOptionsMenu({ groupBy, orderBy, workspaceOrderBy, archivedFilter, onGroupPick, onOrderPick, onWorkspaceOrderPick, onArchivedFilterPick, t }: {\n"
            "  groupBy: SessionGroupBy\n"
            "  orderBy: SessionOrderBy\n"
            "  workspaceOrderBy: WorkspaceOrderBy\n"
            "  archivedFilter: ArchivedFilter\n"
            "  onGroupPick: (mode: SessionGroupBy) => void\n"
            "  onOrderPick: (mode: SessionOrderBy) => void\n"
            "  onWorkspaceOrderPick: (mode: WorkspaceOrderBy) => void\n"
            "  onArchivedFilterPick: (filter: ArchivedFilter) => void\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "        { id: 'updated', label: t('orderBy.updated'), icon: <IconClockOutlineRegular /> },\n"
            "        { type: 'separator' as const, id: 'archived-filter-separator' },\n",
            "replace": "        { id: 'updated', label: t('orderBy.updated'), icon: <IconClockOutlineRegular /> },\n"
            "        { type: 'separator' as const, id: 'workspace-order-separator' },\n"
            "        { type: 'label' as const, id: 'workspace-order', text: t('workspaceOrderBy.label') },\n"
            "        { id: 'workspace-manual', label: t('workspaceOrderBy.manual'), icon: <IconChevronsUpDownOutlineRegular /> },\n"
            "        { id: 'workspace-recent', label: t('workspaceOrderBy.recent'), icon: <IconClockOutlineRegular /> },\n"
            "        { type: 'separator' as const, id: 'archived-filter-separator' },\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "        groupBy,\n"
            "        orderBy,\n"
            "        { default: 'hide-archived', show: 'show-archived', only: 'only-archived' }[archivedFilter],\n",
            "replace": "        groupBy,\n"
            "        orderBy,\n"
            "        workspaceOrderBy === 'recent' ? 'workspace-recent' : 'workspace-manual',\n"
            "        { default: 'hide-archived', show: 'show-archived', only: 'only-archived' }[archivedFilter],\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "        else if (id === 'manual' || id === 'updated') onOrderPick(id)\n",
            "replace": "        else if (id === 'manual' || id === 'updated') onOrderPick(id)\n"
            "        else if (id === 'workspace-manual' || id === 'workspace-recent') onWorkspaceOrderPick(id === 'workspace-recent' ? 'recent' : 'manual')\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "  /** Nest Workspaces under their nearest registered ancestors. */\n"
            "  nestWorkspaces: boolean\n",
            "replace": "  /** Nest Workspaces under their nearest registered ancestors. */\n"
            "  nestWorkspaces: boolean\n"
            "  /** Workspace group order; 'recent' lists each group by its latest Session and turns Workspace row drag (the manual-order gesture) off. */\n"
            "  workspaceOrderBy: WorkspaceOrderBy\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "  nestWorkspaces, groupExpansion, setGroupExpanded,\n",
            "replace": "  nestWorkspaces, workspaceOrderBy, groupExpansion, setGroupExpanded,\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "      expandedGroups,\n"
            "      ungroupedOrder: ungroupedSessionIds,\n"
            "    }),\n"
            "    [list, workspaces, rowState, statuses, expandedGroups, ungroupedSessionIds],\n",
            "replace": "      expandedGroups,\n"
            "      ungroupedOrder: ungroupedSessionIds,\n"
            "      workspaceOrderBy,\n"
            "    }),\n"
            "    [list, workspaces, rowState, statuses, expandedGroups, ungroupedSessionIds, workspaceOrderBy],\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "    const workspaceDragProps = workspaceId === undefined ? undefined : {\n",
            "replace": "    // Workspace row drag is the Manual-order gesture; under 'recent' the\n"
            "    // registry order is not what the list shows.\n"
            "    const workspaceDragProps = workspaceId === undefined || workspaceOrderBy === 'recent' ? undefined : {\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "  const orderBy = useStore(s => s.orderBy)\n"
            "  // Persisted view blobs written before the archived filter existed rehydrate\n",
            "replace": "  const orderBy = useStore(s => s.orderBy)\n"
            "  // Older view blobs predate the Workspace group order; they read as the registry order.\n"
            "  const workspaceOrderBy = useStore(s => s.workspaceOrderBy ?? 'manual')\n"
            "  // Persisted view blobs written before the archived filter existed rehydrate\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "              groupBy={groupBy}\n"
            "              orderBy={orderBy}\n"
            "              archivedFilter={archivedFilter}\n"
            "              onGroupPick={actions.setGroupBy}\n"
            "              onOrderPick={(mode) => { actions.setOrderBy(mode, activeSessionOrders) }}\n",
            "replace": "              groupBy={groupBy}\n"
            "              orderBy={orderBy}\n"
            "              workspaceOrderBy={workspaceOrderBy}\n"
            "              archivedFilter={archivedFilter}\n"
            "              onGroupPick={actions.setGroupBy}\n"
            "              onOrderPick={(mode) => { actions.setOrderBy(mode, activeSessionOrders) }}\n"
            "              onWorkspaceOrderPick={actions.setWorkspaceOrderBy}\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "animationResetKey={`${groupBy}/${orderBy}/${archivedFilter}`}\n",
            "replace": "animationResetKey={`${groupBy}/${orderBy}/${workspaceOrderBy}/${archivedFilter}`}\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/rows/WorkspaceBrowser.tsx"],
            "find": "                nestWorkspaces={groupBy === 'workspace-tree'}\n",
            "replace": "                nestWorkspaces={groupBy === 'workspace-tree'}\n"
            "                workspaceOrderBy={workspaceOrderBy}\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/locales.ts"],
            "find": "  'orderBy.updated': '最近更新',\n",
            "replace": "  'orderBy.updated': '最近更新',\n"
            "  'workspaceOrderBy.label': '项目排序',\n"
            "  'workspaceOrderBy.manual': '手动排序',\n"
            "  'workspaceOrderBy.recent': '按最近使用',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"orderBy.updated\": \"最近更新\",\n",
            "replace": "\t\t\t\"orderBy.updated\": \"最近更新\",\n"
            "\t\t\t\"workspaceOrderBy.label\": \"项目排序\",\n"
            "\t\t\t\"workspaceOrderBy.manual\": \"手动排序\",\n"
            "\t\t\t\"workspaceOrderBy.recent\": \"按最近使用\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/locales.ts"],
            "find": "  'orderBy.updated': 'Last updated',\n",
            "replace": "  'orderBy.updated': 'Last updated',\n"
            "  'workspaceOrderBy.label': 'Project order',\n"
            "  'workspaceOrderBy.manual': 'Manual',\n"
            "  'workspaceOrderBy.recent': 'Recently used',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"orderBy.updated\": \"Last updated\",\n",
            "replace": "\t\t\t\"orderBy.updated\": \"Last updated\",\n"
            "\t\t\t\"workspaceOrderBy.label\": \"Project order\",\n"
            "\t\t\t\"workspaceOrderBy.manual\": \"Manual\",\n"
            "\t\t\t\"workspaceOrderBy.recent\": \"Recently used\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/locales.ts"],
            "find": "  'orderBy.updated': '最終更新',\n",
            "replace": "  'orderBy.updated': '最終更新',\n"
            "  'workspaceOrderBy.label': 'プロジェクトの並び順',\n"
            "  'workspaceOrderBy.manual': '手動',\n"
            "  'workspaceOrderBy.recent': '最近の使用順',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"orderBy.updated\": \"最終更新\",\n",
            "replace": "\t\t\t\"orderBy.updated\": \"最終更新\",\n"
            "\t\t\t\"workspaceOrderBy.label\": \"プロジェクトの並び順\",\n"
            "\t\t\t\"workspaceOrderBy.manual\": \"手動\",\n"
            "\t\t\t\"workspaceOrderBy.recent\": \"最近の使用順\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/locales.ts"],
            "find": "  'orderBy.updated': 'Última actualización',\n",
            "replace": "  'orderBy.updated': 'Última actualización',\n"
            "  'workspaceOrderBy.label': 'Orden de proyectos',\n"
            "  'workspaceOrderBy.manual': 'Manual',\n"
            "  'workspaceOrderBy.recent': 'Uso reciente',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"orderBy.updated\": \"Última actualización\",\n",
            "replace": "\t\t\t\"orderBy.updated\": \"Última actualización\",\n"
            "\t\t\t\"workspaceOrderBy.label\": \"Orden de proyectos\",\n"
            "\t\t\t\"workspaceOrderBy.manual\": \"Manual\",\n"
            "\t\t\t\"workspaceOrderBy.recent\": \"Uso reciente\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/locales.ts"],
            "find": "  'orderBy.updated': 'Dernière mise à jour',\n",
            "replace": "  'orderBy.updated': 'Dernière mise à jour',\n"
            "  'workspaceOrderBy.label': 'Ordre des projets',\n"
            "  'workspaceOrderBy.manual': 'Manuel',\n"
            "  'workspaceOrderBy.recent': 'Utilisation récente',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"orderBy.updated\": \"Dernière mise à jour\",\n",
            "replace": "\t\t\t\"orderBy.updated\": \"Dernière mise à jour\",\n"
            "\t\t\t\"workspaceOrderBy.label\": \"Ordre des projets\",\n"
            "\t\t\t\"workspaceOrderBy.manual\": \"Manuel\",\n"
            "\t\t\t\"workspaceOrderBy.recent\": \"Utilisation récente\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/locales.ts"],
            "find": "  'orderBy.updated': 'Zuletzt aktualisiert',\n",
            "replace": "  'orderBy.updated': 'Zuletzt aktualisiert',\n"
            "  'workspaceOrderBy.label': 'Projektordnung',\n"
            "  'workspaceOrderBy.manual': 'Manuell',\n"
            "  'workspaceOrderBy.recent': 'Zuletzt verwendet',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"orderBy.updated\": \"Zuletzt aktualisiert\",\n",
            "replace": "\t\t\t\"orderBy.updated\": \"Zuletzt aktualisiert\",\n"
            "\t\t\t\"workspaceOrderBy.label\": \"Projektordnung\",\n"
            "\t\t\t\"workspaceOrderBy.manual\": \"Manuell\",\n"
            "\t\t\t\"workspaceOrderBy.recent\": \"Zuletzt verwendet\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/locales.ts"],
            "find": "  'orderBy.updated': 'Последнее обновление',\n",
            "replace": "  'orderBy.updated': 'Последнее обновление',\n"
            "  'workspaceOrderBy.label': 'Порядок проектов',\n"
            "  'workspaceOrderBy.manual': 'Вручную',\n"
            "  'workspaceOrderBy.recent': 'Недавние',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"orderBy.updated\": \"Последнее обновление\",\n",
            "replace": "\t\t\t\"orderBy.updated\": \"Последнее обновление\",\n"
            "\t\t\t\"workspaceOrderBy.label\": \"Порядок проектов\",\n"
            "\t\t\t\"workspaceOrderBy.manual\": \"Вручную\",\n"
            "\t\t\t\"workspaceOrderBy.recent\": \"Недавние\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["src/client/locales.ts"],
            "find": "  'orderBy.updated': 'Última atualização',\n",
            "replace": "  'orderBy.updated': 'Última atualização',\n"
            "  'workspaceOrderBy.label': 'Ordem dos projetos',\n"
            "  'workspaceOrderBy.manual': 'Manual',\n"
            "  'workspaceOrderBy.recent': 'Uso recente',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"orderBy.updated\": \"Última atualização\",\n",
            "replace": "\t\t\t\"orderBy.updated\": \"Última atualização\",\n"
            "\t\t\t\"workspaceOrderBy.label\": \"Ordem dos projetos\",\n"
            "\t\t\t\"workspaceOrderBy.manual\": \"Manual\",\n"
            "\t\t\t\"workspaceOrderBy.recent\": \"Uso recente\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\tfunction groupByWorkspace(list, workspaces, archived, archivedFilter, ungroupedOrder) {\n",
            "replace": "\t\tfunction groupByWorkspace(list, workspaces, archived, archivedFilter, ungroupedOrder, workspaceOrderBy) {\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\tif (stray.length > 0) groups.push(buildGroup(\"\", void 0, void 0, void 0, \"\", orderedUngrouped(stray, ungroupedOrder, list.byId)));\n"
            "\t\t\treturn groups;\n"
            "\t\t}\n",
            "replace": "\t\t\tif (stray.length > 0) groups.push(buildGroup(\"\", void 0, void 0, void 0, \"\", orderedUngrouped(stray, ungroupedOrder, list.byId)));\n"
            "\t\t\tif (workspaceOrderBy === \"recent\") {\n"
            "\t\t\t\t// Newest Workspace first; every member Session counts, archived or\n"
            "\t\t\t\t// filtered out. Ties keep the registry order (the sort is stable) and\n"
            "\t\t\t\t// the Ungrouped bucket keeps trailing.\n"
            "\t\t\t\tconst lastUsed = new Map(workspaces.map((workspace) => [workspace.workspaceId, workspace.sessionIds.reduce((latest, id) => Math.max(latest, list.byId[id]?.updatedAt ?? 0), 0)]));\n"
            "\t\t\t\tconst recency = (group) => group.workspaceId === void 0 ? -Infinity : lastUsed.get(group.workspaceId) ?? 0;\n"
            "\t\t\t\tgroups.sort((a, b) => recency(b) - recency(a));\n"
            "\t\t\t}\n"
            "\t\t\treturn groups;\n"
            "\t\t}\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "groupByWorkspace(list, workspaces, archived, rowState.archivedFilter, view.ungroupedOrder)) {\n",
            "replace": "groupByWorkspace(list, workspaces, archived, rowState.archivedFilter, view.ungroupedOrder, view.workspaceOrderBy)) {\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\t\tsessionOrderByAccount: {},\n"
            "\t\t\t\t\tarchivedFilter: \"default\"\n"
            "\t\t\t\t}),\n",
            "replace": "\t\t\t\t\tsessionOrderByAccount: {},\n"
            "\t\t\t\t\tarchivedFilter: \"default\",\n"
            "\t\t\t\t\tworkspaceOrderBy: \"manual\"\n"
            "\t\t\t\t}),\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\t\t\td.orderBy = mode;\n"
            "\t\t\t\t\t},\n"
            "\t\t\t\t\tsetGroupExpanded: (d, key, expanded) => {\n",
            "replace": "\t\t\t\t\t\td.orderBy = mode;\n"
            "\t\t\t\t\t},\n"
            "\t\t\t\t\tsetWorkspaceOrderBy: (d, mode) => {\n"
            "\t\t\t\t\t\td.workspaceOrderBy = mode;\n"
            "\t\t\t\t\t},\n"
            "\t\t\t\t\tsetGroupExpanded: (d, key, expanded) => {\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\tfunction ViewOptionsMenu({ groupBy, orderBy, archivedFilter, onGroupPick, onOrderPick, onArchivedFilterPick, t }) {\n",
            "replace": "\t\tfunction ViewOptionsMenu({ groupBy, orderBy, workspaceOrderBy, archivedFilter, onGroupPick, onOrderPick, onWorkspaceOrderPick, onArchivedFilterPick, t }) {\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\t\t{\n"
            "\t\t\t\t\t\ttype: \"separator\",\n"
            "\t\t\t\t\t\tid: \"archived-filter-separator\"\n"
            "\t\t\t\t\t},\n",
            "replace": "\t\t\t\t\t{\n"
            "\t\t\t\t\t\ttype: \"separator\",\n"
            "\t\t\t\t\t\tid: \"workspace-order-separator\"\n"
            "\t\t\t\t\t},\n"
            "\t\t\t\t\t{\n"
            "\t\t\t\t\t\ttype: \"label\",\n"
            "\t\t\t\t\t\tid: \"workspace-order\",\n"
            "\t\t\t\t\t\ttext: t(\"workspaceOrderBy.label\")\n"
            "\t\t\t\t\t},\n"
            "\t\t\t\t\t{\n"
            "\t\t\t\t\t\tid: \"workspace-manual\",\n"
            "\t\t\t\t\t\tlabel: t(\"workspaceOrderBy.manual\"),\n"
            "\t\t\t\t\t\ticon: (0, react_jsx_runtime.jsx)(_deepseek_ai_dsh_client_ui_primitives.IconChevronsUpDownOutlineRegular, {})\n"
            "\t\t\t\t\t},\n"
            "\t\t\t\t\t{\n"
            "\t\t\t\t\t\tid: \"workspace-recent\",\n"
            "\t\t\t\t\t\tlabel: t(\"workspaceOrderBy.recent\"),\n"
            "\t\t\t\t\t\ticon: (0, react_jsx_runtime.jsx)(_deepseek_ai_dsh_client_ui_primitives.IconClockOutlineRegular, {})\n"
            "\t\t\t\t\t},\n"
            "\t\t\t\t\t{\n"
            "\t\t\t\t\t\ttype: \"separator\",\n"
            "\t\t\t\t\t\tid: \"archived-filter-separator\"\n"
            "\t\t\t\t\t},\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\tselectedIds: [\n"
            "\t\t\t\t\tgroupBy,\n"
            "\t\t\t\t\torderBy,\n"
            "\t\t\t\t\t{\n"
            "\t\t\t\t\t\tdefault: \"hide-archived\",\n",
            "replace": "\t\t\t\tselectedIds: [\n"
            "\t\t\t\t\tgroupBy,\n"
            "\t\t\t\t\torderBy,\n"
            "\t\t\t\t\tworkspaceOrderBy === \"recent\" ? \"workspace-recent\" : \"workspace-manual\",\n"
            "\t\t\t\t\t{\n"
            "\t\t\t\t\t\tdefault: \"hide-archived\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\t\telse if (id === \"manual\" || id === \"updated\") onOrderPick(id);\n",
            "replace": "\t\t\t\t\telse if (id === \"manual\" || id === \"updated\") onOrderPick(id);\n"
            "\t\t\t\t\telse if (id === \"workspace-manual\" || id === \"workspace-recent\") onWorkspaceOrderPick(id === \"workspace-recent\" ? \"recent\" : \"manual\");\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "insertWorkspaceBefore, nestWorkspaces, groupExpansion, setGroupExpanded, setSessionOrder, home, t, revealSessionId, onSessionRevealed, shortcuts }) {\n",
            "replace": "insertWorkspaceBefore, nestWorkspaces, workspaceOrderBy, groupExpansion, setGroupExpanded, setSessionOrder, home, t, revealSessionId, onSessionRevealed, shortcuts }) {\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\tungroupedOrder: ungroupedSessionIds\n"
            "\t\t\t}), [\n"
            "\t\t\t\tlist,\n"
            "\t\t\t\tworkspaces,\n"
            "\t\t\t\trowState,\n"
            "\t\t\t\tstatuses,\n"
            "\t\t\t\texpandedGroups,\n"
            "\t\t\t\tungroupedSessionIds\n"
            "\t\t\t]);\n",
            "replace": "\t\t\t\tungroupedOrder: ungroupedSessionIds,\n"
            "\t\t\t\tworkspaceOrderBy\n"
            "\t\t\t}), [\n"
            "\t\t\t\tlist,\n"
            "\t\t\t\tworkspaces,\n"
            "\t\t\t\trowState,\n"
            "\t\t\t\tstatuses,\n"
            "\t\t\t\texpandedGroups,\n"
            "\t\t\t\tungroupedSessionIds,\n"
            "\t\t\t\tworkspaceOrderBy\n"
            "\t\t\t]);\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\tconst workspaceDragProps = workspaceId === void 0 ? void 0 : {\n",
            "replace": "\t\t\t\t// Workspace row drag is the Manual-order gesture; under \"recent\" the\n"
            "\t\t\t\t// registry order is not what the list shows.\n"
            "\t\t\t\tconst workspaceDragProps = workspaceId === void 0 || workspaceOrderBy === \"recent\" ? void 0 : {\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\tconst orderBy = useStore((s) => s.orderBy);\n",
            "replace": "\t\t\tconst orderBy = useStore((s) => s.orderBy);\n"
            "\t\t\t// Older view blobs predate the Workspace group order; they read as the registry order.\n"
            "\t\t\tconst workspaceOrderBy = useStore((s) => s.workspaceOrderBy ?? \"manual\");\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\t\t\t\t\t\torderBy,\n"
            "\t\t\t\t\t\t\t\t\tarchivedFilter,\n"
            "\t\t\t\t\t\t\t\t\tonGroupPick: actions.setGroupBy,\n"
            "\t\t\t\t\t\t\t\t\tonOrderPick: (mode) => {\n"
            "\t\t\t\t\t\t\t\t\t\tactions.setOrderBy(mode, activeSessionOrders);\n"
            "\t\t\t\t\t\t\t\t\t},\n",
            "replace": "\t\t\t\t\t\t\t\t\torderBy,\n"
            "\t\t\t\t\t\t\t\t\tworkspaceOrderBy,\n"
            "\t\t\t\t\t\t\t\t\tarchivedFilter,\n"
            "\t\t\t\t\t\t\t\t\tonGroupPick: actions.setGroupBy,\n"
            "\t\t\t\t\t\t\t\t\tonOrderPick: (mode) => {\n"
            "\t\t\t\t\t\t\t\t\t\tactions.setOrderBy(mode, activeSessionOrders);\n"
            "\t\t\t\t\t\t\t\t\t},\n"
            "\t\t\t\t\t\t\t\t\tonWorkspaceOrderPick: actions.setWorkspaceOrderBy,\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "animationResetKey: `${groupBy}/${orderBy}/${archivedFilter}`,\n",
            "replace": "animationResetKey: `${groupBy}/${orderBy}/${workspaceOrderBy}/${archivedFilter}`,\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-workspace",
            "files": ["lib/client.js"],
            "find": "\t\t\t\t\t\t\tnestWorkspaces: groupBy === \"workspace-tree\",\n",
            "replace": "\t\t\t\t\t\t\tnestWorkspaces: groupBy === \"workspace-tree\",\n"
            "\t\t\t\t\t\t\tworkspaceOrderBy,\n",
        },
    ]
)

# CodeSmith desktop opts out of Tauri's native drag-drop (it claimed every
# HTML5 drag inside the webview, the sidebar's row reordering included), so a
# dropped folder arrives as a path-less webview entry and the composer —
# which cites folders by host path only where a preload answers for them —
# refuses it through this string. Say what is true here: no folder by drag,
# single files fine.
VENDOR_PATCHES.extend(
    [
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["src/client/locales.ts"],
            "find": "  'attachment.directoryDesktopOnly': '只有桌面端支持添加文件夹，浏览器里请添加单个文件',\n",
            "replace": "  'attachment.directoryDesktopOnly': '暂不支持拖入文件夹，请添加单个文件',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"attachment.directoryDesktopOnly\": \"只有桌面端支持添加文件夹，浏览器里请添加单个文件\",\n",
            "replace": "\t\t\t\"attachment.directoryDesktopOnly\": \"暂不支持拖入文件夹，请添加单个文件\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["src/client/locales.ts"],
            "find": "  'attachment.directoryDesktopOnly': 'Folders can only be added in the desktop app; add individual files in the browser',\n",
            "replace": "  'attachment.directoryDesktopOnly': 'Folders cannot be added by drag; add individual files',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"attachment.directoryDesktopOnly\": \"Folders can only be added in the desktop app; add individual files in the browser\",\n",
            "replace": "\t\t\t\"attachment.directoryDesktopOnly\": \"Folders cannot be added by drag; add individual files\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["src/client/locales.ts"],
            "find": "  'attachment.directoryDesktopOnly': 'フォルダはデスクトップアプリでのみ追加できます。ブラウザでは個別のファイルを追加してください',\n",
            "replace": "  'attachment.directoryDesktopOnly': 'フォルダは追加できません。個別のファイルを追加してください',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"attachment.directoryDesktopOnly\": \"フォルダはデスクトップアプリでのみ追加できます。ブラウザでは個別のファイルを追加してください\",\n",
            "replace": "\t\t\t\"attachment.directoryDesktopOnly\": \"フォルダは追加できません。個別のファイルを追加してください\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["src/client/locales.ts"],
            "find": "  'attachment.directoryDesktopOnly': 'Las carpetas sólo se pueden agregar en la aplicación de escritorio; agregar archivos individuales en el navegador',\n",
            "replace": "  'attachment.directoryDesktopOnly': 'No se pueden agregar carpetas; agregue archivos individuales',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"attachment.directoryDesktopOnly\": \"Las carpetas sólo se pueden agregar en la aplicación de escritorio; agregar archivos individuales en el navegador\",\n",
            "replace": "\t\t\t\"attachment.directoryDesktopOnly\": \"No se pueden agregar carpetas; agregue archivos individuales\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["src/client/locales.ts"],
            "find": "  'attachment.directoryDesktopOnly': \"Les dossiers ne peuvent être ajoutés que dans l'application de bureau\xa0; ajouter des fichiers individuels dans le navigateur\",\n",
            "replace": "  'attachment.directoryDesktopOnly': 'Les dossiers ne peuvent pas être ajoutés ; ajoutez des fichiers individuels',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"attachment.directoryDesktopOnly\": \"Les dossiers ne peuvent être ajoutés que dans l'application de bureau\\xA0; ajouter des fichiers individuels dans le navigateur\",\n",
            "replace": "\t\t\t\"attachment.directoryDesktopOnly\": \"Les dossiers ne peuvent pas être ajoutés ; ajoutez des fichiers individuels\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["src/client/locales.ts"],
            "find": "  'attachment.directoryDesktopOnly': 'Ordner können nur in der Desktop-App hinzugefügt werden; einzelne Dateien im Browser hinzufügen',\n",
            "replace": "  'attachment.directoryDesktopOnly': 'Ordner können nicht hinzugefügt werden; einzelne Dateien hinzufügen',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"attachment.directoryDesktopOnly\": \"Ordner können nur in der Desktop-App hinzugefügt werden; einzelne Dateien im Browser hinzufügen\",\n",
            "replace": "\t\t\t\"attachment.directoryDesktopOnly\": \"Ordner können nicht hinzugefügt werden; einzelne Dateien hinzufügen\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["src/client/locales.ts"],
            "find": "  'attachment.directoryDesktopOnly': 'Папки можно добавлять только в настольном приложении; добавлять отдельные файлы в браузере',\n",
            "replace": "  'attachment.directoryDesktopOnly': 'Папки добавить нельзя; добавляйте отдельные файлы',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"attachment.directoryDesktopOnly\": \"Папки можно добавлять только в настольном приложении; добавлять отдельные файлы в браузере\",\n",
            "replace": "\t\t\t\"attachment.directoryDesktopOnly\": \"Папки добавить нельзя; добавляйте отдельные файлы\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["src/client/locales.ts"],
            "find": "  'attachment.directoryDesktopOnly': 'As pastas só podem ser adicionadas no aplicativo de desktop; adicione arquivos individuais no navegador',\n",
            "replace": "  'attachment.directoryDesktopOnly': 'Não é possível adicionar pastas; adicione arquivos individuais',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"attachment.directoryDesktopOnly\": \"As pastas só podem ser adicionadas no aplicativo de desktop; adicione arquivos individuais no navegador\",\n",
            "replace": "\t\t\t\"attachment.directoryDesktopOnly\": \"Não é possível adicionar pastas; adicione arquivos individuais\",\n",
        },
    ]
)

# The Session header's breadcrumb names the thread by its id, not by its
# title. Upstream renders `displayTitle` there (durable title, else the
# project directory basename, else the id), so an untitled session read as
# its working directory and a titled one as its first prompt — the founder
# wants the id the logs and `session/list` name. Only the crumb text moves:
# the sidebar row, the rename/archive prompts, and the context-menu trigger
# keep `displayTitle`; the no-ancestry fallback already printed the id.
VENDOR_PATCHES.extend(
    [
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["src/client/skeleton/ConversationSession.tsx"],
            "find": "{summary.displayTitle}",
            "replace": "{summary.id}",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-conversation",
            "files": ["lib/client.js"],
            "find": "children: summary.displayTitle\n",
            "replace": "children: summary.id\n",
        },
    ]
)


# Color themes beside light/dark (Catppuccin Mocha, Solarized Light, Ubuntu
# Dark): the preference enum, the scheme map and the palette tables live in
# theme-settings.ts and are mirrored by hand into the two prebuilt bundles and
# the type declarations (no upstream build here); the Appearance row gains a
# swatch cube per palette and every dictionary the labels. Entries are per
# file because the TS source and the bundles format the same edit differently;
# brand-bearing tokens are written in the upstream vocabulary so the rewriter
# lands on the committed vendored text.
VENDOR_PATCHES.extend(
    [
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/theme-settings.ts"],
            "find": "/** Theme preferences stored in the Host user-settings document. */\n\nimport z from '@deepseek-ai/schemastery'\n\n/** Built-in preferences accepted at the registry and settings boundaries. */\nexport const THEME_PREFERENCES = ['light', 'dark', 'system'] as const\n\n/** Settings namespace owned by the theme plugin. */",
            "replace": "/**\n * Theme preferences stored in the Host user-settings document, plus the token\n * tables of the color themes built in beside light/dark (shared by the Host\n * boot script and the browser registry).\n */\n\nimport z from '@deepseek-ai/dsh-schemastery'\n\n/** Built-in preferences accepted at the registry and settings boundaries. */\nexport const THEME_PREFERENCES = ['light', 'dark', 'system', 'catppuccin-mocha', 'solarized-light', 'ubuntu-dark'] as const\n\n/** Settings namespace owned by the theme plugin. */",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/theme-settings.ts"],
            "find": '/** Theme preference persisted by the product Appearance row. */\nexport type ThemePreference = typeof THEME_PREFERENCES[number]\n\n/** Default preference when the user-settings document has no override. */',
            "replace": "/** Theme preference persisted by the product Appearance row. */\nexport type ThemePreference = typeof THEME_PREFERENCES[number]\n\n/**\n * Base palette each built-in preference renders on; `system` follows the OS.\n * The Host boot script and the client registry both read the scheme from here,\n * never from the id.\n */\nexport type ThemeColorScheme = 'light' | 'dark' | 'system'\n\n/** Base palette per built-in preference. */\nexport const THEME_COLOR_SCHEMES = {\n  light: 'light', dark: 'dark', system: 'system', 'catppuccin-mocha': 'dark', 'solarized-light': 'light', 'ubuntu-dark': 'dark',\n} as const satisfies Record<ThemePreference, ThemeColorScheme>\n\n/** Alias-layer token overrides applied as inline variables over the base palette (`--dsw-alias-*`, `--dsw-specific-*`, menu fills, `--shiki-token-*`). */\nexport type ThemePalette = Readonly<Record<string, string>>\n\n/**\n * Token tables of the color themes built in beside light/dark, mapped from the\n * official Catppuccin Mocha, Solarized Light and Ubuntu Yaru swatches onto the\n * alias sheet; the shiki syntax tokens and the diff colors ride along because the base\n * sheets key those only on the dark attribute. Solarized Light's accent, state\n * and diff-marker colors sit one step deeper than the official swatches: the\n * official values are 3.0–3.4:1 on the cream base, under AA for text. Mocha's\n * layer-1 and layer-3 are the base↔surface0↔surface1 midpoints so inputs,\n * toolbars and nested fields lift as gently as they do on the neutral palettes.\n * Ubuntu Dark steps the dark→mid→light aubergine line for its surfaces and\n * lightens the official orange, green and red (HSL +12–25%) where they read as\n * text; the ink on its orange fills is dark aubergine instead of Yaru's white\n * (5.1:1 against 3.4:1).\n *\n * Known limitations (recorded beside the behaviour it owns):\n *\n * - The sidebar terminal's ANSI 16 colors stay xterm's defaults (it follows\n *   only the resolved background/foreground), as under light/dark.\n * - `--dsw-static-*` consumers (illustrations, the selected cube's border) and\n *   the sheets' own `body[data-ds-dark-theme]` rules keep their base values.\n */\nexport const THEME_PALETTES: Readonly<Record<'catppuccin-mocha' | 'solarized-light' | 'ubuntu-dark', ThemePalette>> = Object.freeze({\n  /** Catppuccin Mocha: base, mantle and crust surfaces; pastel accents. */\n  'catppuccin-mocha': Object.freeze({\n    '--dsw-alias-bg-base': '#1e1e2e',\n    '--dsw-alias-bg-layer-1': '#282839',\n    '--dsw-alias-bg-layer-2': '#313244',\n    '--dsw-alias-bg-layer-3': '#3b3c4f',\n    '--dsw-alias-bg-overlay': '#45475a',\n    '--dsw-alias-bg-module-platform': '#313244',\n    '--dsw-alias-bg-multi-select': '#181825',\n    '--dsw-alias-bg-skeleton': 'rgba(205, 214, 244, 0.08)',\n    '--dsw-alias-border-inverted': 'rgba(205, 214, 244, 0.06)',\n    '--dsw-alias-border-inverted2': 'rgba(205, 214, 244, 0.08)',\n    '--dsw-alias-border-l1': 'rgba(205, 214, 244, 0.06)',\n    '--dsw-alias-border-l2-darkmode-thin': 'rgba(205, 214, 244, 0.06)',\n    '--dsw-alias-border-l2': 'rgba(205, 214, 244, 0.12)',\n    '--dsw-alias-border-l3': 'rgba(205, 214, 244, 0.16)',\n    '--dsw-alias-border-l4': 'rgba(205, 214, 244, 0.20)',\n    '--dsw-alias-brand-primary': '#89b4fa',\n    '--dsw-alias-brand-primary-new-colorprimary-new-color': '#89b4fa',\n    '--dsw-alias-brand-text': '#cdd6f4',\n    '--dsw-alias-button-contrast-fill': '#cdd6f4',\n    '--dsw-alias-button-elevated-fill': '#313244',\n    '--dsw-alias-button-floating-fill': '#181825',\n    '--dsw-alias-button-floating-hover': '#313244',\n    '--dsw-alias-button-ghost-active-border': '#585b70',\n    '--dsw-alias-button-ghost-active-fill': '#313244',\n    '--dsw-alias-button-ghost-active-hover': '#45475a',\n    '--dsw-alias-button-info-fill': '#74c7ec',\n    '--dsw-alias-button-info-hover': '#89dceb',\n    '--dsw-alias-button-primary-dimmed': '#45475a',\n    '--dsw-alias-button-primary-hover': '#9bbffb',\n    '--dsw-alias-interactive-bg-active': 'rgba(205, 214, 244, 0.14)',\n    '--dsw-alias-interactive-bg-hover-accent': 'rgba(205, 214, 244, 0.24)',\n    '--dsw-alias-interactive-bg-hover-danger': 'rgba(243, 139, 168, 0.15)',\n    '--dsw-alias-interactive-bg-hover-solid': '#313244',\n    '--dsw-alias-interactive-bg-hover': 'rgba(205, 214, 244, 0.08)',\n    '--dsw-alias-label-caption': '#7f849c',\n    '--dsw-alias-label-deep-diving': '#b4befe',\n    '--dsw-alias-label-deep-diving-shimmer': 'rgba(180, 190, 254, 0.35)',\n    '--dsw-alias-label-dimmed': '#585b70',\n    '--dsw-alias-label-primary-bluish': '#89b4fa',\n    '--dsw-alias-label-primary-dimmed': '#bac2de',\n    '--dsw-alias-label-primary-foreground': '#1e1e2e',\n    '--dsw-alias-label-primary-inverted': '#1e1e2e',\n    '--dsw-alias-label-primary': '#cdd6f4',\n    '--dsw-alias-label-secondary': '#a6adc8',\n    '--dsw-alias-label-shimmer': 'rgba(205, 214, 244, 0.3)',\n    '--dsw-alias-label-tertiary': '#7f849c',\n    '--dsw-alias-link': '#89b4fa',\n    '--dsw-alias-markdown-citation': '#313244',\n    '--dsw-alias-markdown-code-block-banner': '#11111b',\n    '--dsw-alias-markdown-code-block': '#181825',\n    '--dsw-alias-markdown-code-segment-selected': '#313244',\n    '--dsw-alias-markdown-code-segment-unselected': '#181825',\n    '--dsw-alias-markdown-inline-code': '#313244',\n    '--dsw-alias-markdown-placeholder': '#313244',\n    '--dsw-alias-markdown-tag': '#313244',\n    '--dsw-alias-scrollbar-bg-l1': '#313244',\n    '--dsw-alias-scrollbar-bg-l2': '#45475a',\n    '--dsw-alias-scrollbar-hover-l1': '#45475a',\n    '--dsw-alias-scrollbar-hover-l2': '#585b70',\n    '--dsw-alias-state-business-primary': '#89b4fa',\n    '--dsw-alias-state-business-tertiary': 'rgba(137, 180, 250, 0.16)',\n    '--dsw-alias-code-diff-added': 'rgba(166, 227, 161, 0.12)',\n    '--dsw-alias-code-diff-deleted': 'rgba(243, 139, 168, 0.12)',\n    '--dsw-alias-file-diff-added-bg': 'rgb(38 48 44)',\n    '--dsw-alias-file-diff-added-gutter': 'rgb(30 38 36)',\n    '--dsw-alias-file-diff-added-marker': '#a6e3a1',\n    '--dsw-alias-file-diff-deleted-bg': 'rgb(54 38 48)',\n    '--dsw-alias-file-diff-deleted-gutter': 'rgb(44 30 40)',\n    '--dsw-alias-file-diff-deleted-marker': '#f38ba8',\n    '--dsw-alias-state-done-primary': '#cba6f7',\n    '--dsw-alias-state-error-primary': '#f38ba8',\n    '--dsw-alias-state-error-secondary': '#f38ba8',\n    '--dsw-alias-state-idle-primary': '#6c7086',\n    '--dsw-alias-state-success-primary': '#a6e3a1',\n    '--dsw-alias-state-success-secondary': '#a6e3a1',\n    '--dsw-alias-state-success-tertiary': 'rgba(166, 227, 161, 0.15)',\n    '--dsw-alias-state-warn-label': '#f9e2af',\n    '--dsw-alias-state-warn-primary': '#f9e2af',\n    '--dsw-alias-state-warn-secondary': '#f9e2af',\n    '--dsw-alias-state-warn-tertiary': 'rgba(249, 226, 175, 0.15)',\n    '--dsw-alias-switch-thumb': '#a6adc8',\n    '--dsw-alias-toast-bg': '#45475a',\n    '--dsw-alias-toast-label': '#cdd6f4',\n    '--dsw-alias-tooltip-bg': '#45475a',\n    '--dsw-menu-surface-fill': 'rgba(49, 50, 68, 0.72)',\n    '--dsw-alias-menu-group-header-fill': 'rgba(49, 50, 68, 0.94)',\n    '--dsw-specific-bubble-highlight': '#45475a',\n    '--dsw-specific-bubble': '#313244',\n    '--dsw-specific-input-major': '#181825',\n    '--dsw-specific-login-input': '#11111b',\n    '--dsw-specific-selector': '#313244',\n    '--dsw-specific-sidebar-fill': '#181825',\n    '--dsw-specific-sidebar-nav-item-active-accent': '#313244',\n    '--dsw-specific-sidebar-nav-item-active': '#313244',\n    '--dsw-specific-tip': '#313244',\n    '--dsw-specific-menu': 'rgba(49, 50, 68, 0.94)',\n    '--dsw-alias-label-document-preview': '#a6adc8',\n    '--shiki-token-constant': '#fab387',\n    '--shiki-token-string': '#a6e3a1',\n    '--shiki-token-comment': '#6c7086',\n    '--shiki-token-keyword': '#cba6f7',\n    '--shiki-token-parameter': '#eba0ac',\n    '--shiki-token-function': '#89b4fa',\n    '--shiki-token-string-expression': '#94e2d5',\n    '--shiki-token-punctuation': '#9399b2',\n    '--shiki-token-link': '#89b4fa',\n  }),\n  /** Solarized Light: base3 canvas and base2 panels; accent and markers deepened one step for AA. */\n  'solarized-light': Object.freeze({\n    '--dsw-alias-bg-base': '#fdf6e3',\n    '--dsw-alias-bg-layer-1': '#fdf6e3',\n    '--dsw-alias-bg-layer-2': '#fdf6e3',\n    '--dsw-alias-bg-layer-3': '#fdf6e3',\n    '--dsw-alias-bg-overlay': '#eee8d5',\n    '--dsw-alias-bg-module-platform': '#eee8d5',\n    '--dsw-alias-bg-multi-select': '#eee8d5',\n    '--dsw-alias-bg-skeleton': 'rgba(7, 54, 66, 0.05)',\n    '--dsw-alias-border-l1': 'rgba(7, 54, 66, 0.06)',\n    '--dsw-alias-border-l2-darkmode-thin': 'rgba(7, 54, 66, 0.10)',\n    '--dsw-alias-border-l2': 'rgba(7, 54, 66, 0.14)',\n    '--dsw-alias-border-l3': 'rgba(7, 54, 66, 0.18)',\n    '--dsw-alias-border-l4': 'rgba(7, 54, 66, 0.22)',\n    '--dsw-alias-brand-primary': '#1e6fa8',\n    '--dsw-alias-brand-primary-new-colorprimary-new-color': '#1e6fa8',\n    '--dsw-alias-brand-text': '#073642',\n    '--dsw-alias-button-contrast-fill': '#586e75',\n    '--dsw-alias-button-elevated-fill': '#fdf6e3',\n    '--dsw-alias-button-floating-fill': '#fdf6e3',\n    '--dsw-alias-button-floating-hover': '#eee8d5',\n    '--dsw-alias-button-ghost-active-border': '#93a1a1',\n    '--dsw-alias-button-ghost-active-fill': '#e3ddc8',\n    '--dsw-alias-button-ghost-active-hover': '#ddd6c1',\n    '--dsw-alias-button-info-fill': '#1e6fa8',\n    '--dsw-alias-button-info-hover': '#4085b5',\n    '--dsw-alias-button-primary-dimmed': '#e3ddc8',\n    '--dsw-alias-button-primary-hover': '#4085b5',\n    '--dsw-alias-interactive-bg-active': 'rgba(7, 54, 66, 0.10)',\n    '--dsw-alias-interactive-bg-hover-accent': 'rgba(30, 111, 168, 0.14)',\n    '--dsw-alias-interactive-bg-hover-danger': 'rgba(220, 50, 47, 0.08)',\n    '--dsw-alias-interactive-bg-hover-solid': '#eee8d5',\n    '--dsw-alias-interactive-bg-hover': 'rgba(7, 54, 66, 0.06)',\n    '--dsw-alias-label-caption': '#657b83',\n    '--dsw-alias-label-deep-diving': '#1e6fa8',\n    '--dsw-alias-label-deep-diving-shimmer': 'rgba(30, 111, 168, 0.3)',\n    '--dsw-alias-label-dimmed': '#93a1a1',\n    '--dsw-alias-label-primary-bluish': '#1e6fa8',\n    '--dsw-alias-label-primary-dimmed': '#073642',\n    '--dsw-alias-label-primary-foreground': '#fdf6e3',\n    '--dsw-alias-label-primary-inverted': '#fdf6e3',\n    '--dsw-alias-label-primary': '#073642',\n    '--dsw-alias-label-secondary': '#586e75',\n    '--dsw-alias-label-shimmer': 'rgba(7, 54, 66, 0.3)',\n    '--dsw-alias-label-tertiary': '#657b83',\n    '--dsw-alias-link': '#1e6fa8',\n    '--dsw-alias-markdown-citation': '#e3ddc8',\n    '--dsw-alias-markdown-code-block-banner': '#e8e2cf',\n    '--dsw-alias-markdown-code-block': '#eee8d5',\n    '--dsw-alias-markdown-code-segment-selected': '#fdf6e3',\n    '--dsw-alias-markdown-code-segment-unselected': '#e8e2cf',\n    '--dsw-alias-markdown-inline-code': '#eee8d5',\n    '--dsw-alias-markdown-placeholder': '#eee8d5',\n    '--dsw-alias-markdown-tag': '#e8e2cf',\n    '--dsw-alias-scrollbar-bg-l1': '#ddd6c1',\n    '--dsw-alias-scrollbar-bg-l2': '#ddd6c1',\n    '--dsw-alias-scrollbar-hover-l1': '#c9c1a8',\n    '--dsw-alias-scrollbar-hover-l2': '#c9c1a8',\n    '--dsw-alias-state-business-primary': '#1e6fa8',\n    '--dsw-alias-state-business-tertiary': '#dbe7ec',\n    '--dsw-alias-code-diff-added': 'rgba(133, 153, 0, 0.16)',\n    '--dsw-alias-code-diff-deleted': 'rgba(220, 50, 47, 0.12)',\n    '--dsw-alias-file-diff-added-bg': 'rgb(231 229 186)',\n    '--dsw-alias-file-diff-added-gutter': 'rgb(241 237 205)',\n    '--dsw-alias-file-diff-added-marker': '#667600',\n    '--dsw-alias-file-diff-deleted-bg': 'rgb(249 222 205)',\n    '--dsw-alias-file-diff-deleted-gutter': 'rgb(251 234 218)',\n    '--dsw-alias-file-diff-deleted-marker': '#c9302c',\n    '--dsw-alias-state-done-primary': '#6c71c4',\n    '--dsw-alias-state-error-primary': '#c9302c',\n    '--dsw-alias-state-error-secondary': '#c9302c',\n    '--dsw-alias-state-idle-primary': '#93a1a1',\n    '--dsw-alias-state-success-primary': '#667600',\n    '--dsw-alias-state-success-secondary': '#667600',\n    '--dsw-alias-state-success-tertiary': '#e3e7cc',\n    '--dsw-alias-state-warn-label': '#8a6800',\n    '--dsw-alias-state-warn-primary': '#a07800',\n    '--dsw-alias-state-warn-secondary': '#a07800',\n    '--dsw-alias-state-warn-tertiary': '#efe6c4',\n    '--dsw-alias-switch-thumb': '#fdf6e3',\n    '--dsw-alias-toast-bg': '#073642',\n    '--dsw-alias-toast-label': '#fdf6e3',\n    '--dsw-alias-tooltip-bg': '#073642',\n    '--dsw-menu-surface-fill': 'rgba(253, 246, 227, 0.86)',\n    '--dsw-alias-menu-group-header-fill': 'rgba(238, 232, 213, 0.94)',\n    '--dsw-specific-bubble-highlight': '#e3ddc8',\n    '--dsw-specific-bubble': '#eee8d5',\n    '--dsw-specific-input-major': '#fdf6e3',\n    '--dsw-specific-login-input': '#eee8d5',\n    '--dsw-specific-selector': '#eee8d5',\n    '--dsw-specific-sidebar-fill': '#eee8d5',\n    '--dsw-specific-sidebar-nav-item-active-accent': '#d8e6e3',\n    '--dsw-specific-sidebar-nav-item-active': '#e3ddc8',\n    '--dsw-specific-tip': '#eee8d5',\n    '--dsw-specific-menu': 'rgba(238, 232, 213, 0.94)',\n    '--dsw-alias-label-document-preview': '#586e75',\n    '--shiki-token-constant': '#d33682',\n    '--shiki-token-string': '#2aa198',\n    '--shiki-token-comment': '#93a1a1',\n    '--shiki-token-keyword': '#859900',\n    '--shiki-token-parameter': '#cb4b16',\n    '--shiki-token-function': '#268bd2',\n    '--shiki-token-string-expression': '#2aa198',\n    '--shiki-token-punctuation': '#586e75',\n    '--shiki-token-link': '#1e6fa8',\n  }),\n  /** Ubuntu Dark: the Yaru aubergine surface line under Ubuntu orange; accent text lightened for AA. */\n  'ubuntu-dark': Object.freeze({\n    '--dsw-alias-bg-base': '#421134',\n    '--dsw-alias-bg-layer-1': '#4e1a40',\n    '--dsw-alias-bg-layer-2': '#572149',\n    '--dsw-alias-bg-layer-3': '#5e2750',\n    '--dsw-alias-bg-overlay': '#77216f',\n    '--dsw-alias-bg-module-platform': '#572149',\n    '--dsw-alias-bg-multi-select': '#38092a',\n    '--dsw-alias-bg-skeleton': 'rgba(247, 247, 247, 0.08)',\n    '--dsw-alias-border-inverted': 'rgba(247, 247, 247, 0.06)',\n    '--dsw-alias-border-inverted2': 'rgba(247, 247, 247, 0.08)',\n    '--dsw-alias-border-l1': 'rgba(247, 247, 247, 0.06)',\n    '--dsw-alias-border-l2-darkmode-thin': 'rgba(247, 247, 247, 0.06)',\n    '--dsw-alias-border-l2': 'rgba(247, 247, 247, 0.12)',\n    '--dsw-alias-border-l3': 'rgba(247, 247, 247, 0.16)',\n    '--dsw-alias-border-l4': 'rgba(247, 247, 247, 0.20)',\n    '--dsw-alias-brand-primary': '#e95420',\n    '--dsw-alias-brand-primary-new-colorprimary-new-color': '#e95420',\n    '--dsw-alias-brand-text': '#f7f7f7',\n    '--dsw-alias-button-contrast-fill': '#f7f7f7',\n    '--dsw-alias-button-elevated-fill': '#572149',\n    '--dsw-alias-button-floating-fill': '#38092a',\n    '--dsw-alias-button-floating-hover': '#572149',\n    '--dsw-alias-button-ghost-active-border': '#873b80',\n    '--dsw-alias-button-ghost-active-fill': '#572149',\n    '--dsw-alias-button-ghost-active-hover': '#77216f',\n    '--dsw-alias-button-info-fill': '#007aa6',\n    '--dsw-alias-button-info-hover': '#0098cf',\n    '--dsw-alias-button-primary-dimmed': '#77216f',\n    '--dsw-alias-button-primary-hover': '#f08966',\n    '--dsw-alias-interactive-bg-active': 'rgba(247, 247, 247, 0.14)',\n    '--dsw-alias-interactive-bg-hover-accent': 'rgba(247, 247, 247, 0.24)',\n    '--dsw-alias-interactive-bg-hover-danger': 'rgba(239, 110, 125, 0.15)',\n    '--dsw-alias-interactive-bg-hover-solid': '#572149',\n    '--dsw-alias-interactive-bg-hover': 'rgba(247, 247, 247, 0.08)',\n    '--dsw-alias-label-caption': '#b181ac',\n    '--dsw-alias-label-deep-diving': '#c6a7c4',\n    '--dsw-alias-label-deep-diving-shimmer': 'rgba(198, 167, 196, 0.35)',\n    '--dsw-alias-label-dimmed': '#873b80',\n    '--dsw-alias-label-primary-bluish': '#ee7f58',\n    '--dsw-alias-label-primary-dimmed': '#d4bdd2',\n    '--dsw-alias-label-primary-foreground': '#2c001e',\n    '--dsw-alias-label-primary-inverted': '#2c001e',\n    '--dsw-alias-label-primary': '#f7f7f7',\n    '--dsw-alias-label-secondary': '#c7a7c4',\n    '--dsw-alias-label-shimmer': 'rgba(247, 247, 247, 0.3)',\n    '--dsw-alias-label-tertiary': '#b181ac',\n    '--dsw-alias-link': '#ee7f58',\n    '--dsw-alias-markdown-citation': '#572149',\n    '--dsw-alias-markdown-code-block-banner': '#2c001e',\n    '--dsw-alias-markdown-code-block': '#38092a',\n    '--dsw-alias-markdown-code-segment-selected': '#572149',\n    '--dsw-alias-markdown-code-segment-unselected': '#38092a',\n    '--dsw-alias-markdown-inline-code': '#572149',\n    '--dsw-alias-markdown-placeholder': '#572149',\n    '--dsw-alias-markdown-tag': '#572149',\n    '--dsw-alias-scrollbar-bg-l1': '#572149',\n    '--dsw-alias-scrollbar-bg-l2': '#77216f',\n    '--dsw-alias-scrollbar-hover-l1': '#77216f',\n    '--dsw-alias-scrollbar-hover-l2': '#873b80',\n    '--dsw-alias-state-business-primary': '#ee7f58',\n    '--dsw-alias-state-business-tertiary': 'rgba(238, 127, 88, 0.16)',\n    '--dsw-alias-code-diff-added': 'rgba(20, 187, 45, 0.12)',\n    '--dsw-alias-code-diff-deleted': 'rgba(239, 110, 125, 0.12)',\n    '--dsw-alias-file-diff-added-bg': 'rgb(52 68 50)',\n    '--dsw-alias-file-diff-added-gutter': 'rgb(41 53 39)',\n    '--dsw-alias-file-diff-added-marker': '#14bb2d',\n    '--dsw-alias-file-diff-deleted-bg': 'rgb(118 45 74)',\n    '--dsw-alias-file-diff-deleted-gutter': 'rgb(92 35 58)',\n    '--dsw-alias-file-diff-deleted-marker': '#ef6e7d',\n    '--dsw-alias-state-done-primary': '#ac7daa',\n    '--dsw-alias-state-error-primary': '#ef6e7d',\n    '--dsw-alias-state-error-secondary': '#ef6e7d',\n    '--dsw-alias-state-idle-primary': '#836b80',\n    '--dsw-alias-state-success-primary': '#14bb2d',\n    '--dsw-alias-state-success-secondary': '#14bb2d',\n    '--dsw-alias-state-success-tertiary': 'rgba(20, 187, 45, 0.15)',\n    '--dsw-alias-state-warn-label': '#f99b11',\n    '--dsw-alias-state-warn-primary': '#f99b11',\n    '--dsw-alias-state-warn-secondary': '#f99b11',\n    '--dsw-alias-state-warn-tertiary': 'rgba(249, 155, 17, 0.15)',\n    '--dsw-alias-switch-thumb': '#c7a7c4',\n    '--dsw-alias-toast-bg': '#77216f',\n    '--dsw-alias-toast-label': '#f7f7f7',\n    '--dsw-alias-tooltip-bg': '#77216f',\n    '--dsw-menu-surface-fill': 'rgba(87, 33, 73, 0.72)',\n    '--dsw-alias-menu-group-header-fill': 'rgba(87, 33, 73, 0.94)',\n    '--dsw-specific-bubble-highlight': '#77216f',\n    '--dsw-specific-bubble': '#572149',\n    '--dsw-specific-input-major': '#38092a',\n    '--dsw-specific-login-input': '#2c001e',\n    '--dsw-specific-selector': '#572149',\n    '--dsw-specific-sidebar-fill': '#38092a',\n    '--dsw-specific-sidebar-nav-item-active-accent': '#572149',\n    '--dsw-specific-sidebar-nav-item-active': '#572149',\n    '--dsw-specific-tip': '#572149',\n    '--dsw-specific-menu': 'rgba(87, 33, 73, 0.94)',\n    '--dsw-alias-label-document-preview': '#c7a7c4',\n    '--shiki-token-constant': '#f99b11',\n    '--shiki-token-string': '#14bb2d',\n    '--shiki-token-comment': '#878787',\n    '--shiki-token-keyword': '#ee7f58',\n    '--shiki-token-parameter': '#b992b7',\n    '--shiki-token-function': '#19b6ee',\n    '--shiki-token-string-expression': '#48c5f2',\n    '--shiki-token-punctuation': '#aea79f',\n    '--shiki-token-link': '#ee7f58',\n  }),\n})\n\n/** Default preference when the user-settings document has no override. */"
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/boot-theme.ts"],
            "find": "import type { IndexInjection } from '@deepseek-ai/dsh-host-webserver'\nimport {\n  DEFAULT_FONT_SIZES, DEFAULT_PREFERENCE, FONT_ROLES, FONT_SIZE_SPECS, fontFamilyVariable, normalizeFontFamily,\n  type FontFamilies, type FontSizes, type ThemePreference,\n} from './theme-settings.ts'\n\nconst LIGHT_BACKGROUND = '#fff'\nconst DARK_BACKGROUND = '#151517'\n\n/** CSS that colors the document canvas before any script executes. */\nfunction bootThemeStyle(preference: ThemePreference): string {\n  const light = `:root{color-scheme:light}body{background-color:${LIGHT_BACKGROUND};--dsh-boot-bg:${LIGHT_BACKGROUND}}`\n  const dark = `:root{color-scheme:dark}body{background-color:${DARK_BACKGROUND};--dsh-boot-bg:${DARK_BACKGROUND}}`\n  if (preference === 'light') return light\n  if (preference === 'dark') return dark\n  return `${light}@media(prefers-color-scheme:dark){${dark}}`\n}\n",
            "replace": "import type { IndexInjection } from '@deepseek-ai/dsh-host-webserver'\nimport {\n  DEFAULT_FONT_SIZES, DEFAULT_PREFERENCE, FONT_ROLES, FONT_SIZE_SPECS, THEME_COLOR_SCHEMES, THEME_PALETTES,\n  fontFamilyVariable, normalizeFontFamily,\n  type FontFamilies, type FontSizes, type ThemePreference,\n} from './theme-settings.ts'\n\nconst LIGHT_BACKGROUND = '#fff'\nconst DARK_BACKGROUND = '#151517'\n\n/** The palette's own canvas for a color theme; the base pair and `system` return undefined. */\nfunction paletteBackground(preference: ThemePreference): string | undefined {\n  return preference === 'light' || preference === 'dark' || preference === 'system'\n    ? undefined\n    : THEME_PALETTES[preference]['--dsw-alias-bg-base']\n}\n\n/** CSS that colors the document canvas before any script executes. */\nfunction bootThemeStyle(preference: ThemePreference): string {\n  const canvas = (scheme: 'light' | 'dark'): string => {\n    const background = paletteBackground(preference) ?? (scheme === 'dark' ? DARK_BACKGROUND : LIGHT_BACKGROUND)\n    return `:root{color-scheme:${scheme}}body{background-color:${background};--dsh-boot-bg:${background}}`\n  }\n  const scheme = THEME_COLOR_SCHEMES[preference]\n  if (scheme === 'system') return `${canvas('light')}@media(prefers-color-scheme:dark){${canvas('dark')}`\n  return canvas(scheme)\n}\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/boot-theme.ts"],
            "find": "  }).join('')\n  return `(() => {\n  const preference = ${JSON.stringify(preference)}\n  const systemDark = preference === 'system'\n    && typeof matchMedia !== 'undefined'\n    && matchMedia('(prefers-color-scheme: dark)').matches\n  const dark = preference === 'dark' || systemDark\n  document.documentElement.dataset.dsThemeSource = preference\n  document.body.toggleAttribute('data-ds-dark-theme', dark)${sizes}${families}\n})()`",
            "replace": "  }).join('')\n  return `(() => {\n  const scheme = ${JSON.stringify(THEME_COLOR_SCHEMES[preference])}\n  const systemDark = scheme === 'system'\n    && typeof matchMedia !== 'undefined'\n    && matchMedia('(prefers-color-scheme: dark)').matches\n  const dark = scheme === 'dark' || systemDark\n  document.documentElement.dataset.dsThemeSource = scheme\n  document.body.toggleAttribute('data-ds-dark-theme', dark)${sizes}${families}\n})()`",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/index.ts"],
            "find": "/**\n * Browser theme registry over the `--dsw-*` token stylesheets. The service\n * owns the live theme preference (light/dark/system), resolves `system` through\n * `prefers-color-scheme`, and publishes immutable snapshots; it never touches\n * the DOM — ui-layout's presenter consumes the resolved snapshot. The Host",
            "replace": "/**\n * Browser theme registry over the `--dsw-*` token stylesheets. The service\n * owns the live theme preference (light/dark/system and the color themes built\n * in beside them), resolves `system` through\n * `prefers-color-scheme`, and publishes immutable snapshots; it never touches\n * the DOM — ui-layout's presenter consumes the resolved snapshot. The Host",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/index.ts"],
            "find": "  DEFAULT_FONT_SIZES, DEFAULT_PREFERENCE, FONT_FAMILY_FIELDS, FONT_ROLES, FONT_SIZE_SPECS,\n  fontFamilyVariable, isFontSize, isThemePreference, normalizeFontFamily, sectionFontSizes,\n  THEME_PREFERENCE_FIELD, THEME_SETTINGS_NAMESPACE,\n  type FontFamilies, type FontRole, type FontSizes, type ThemePreference, type ThemeSettings,\n} from '../theme-settings.ts'",
            "replace": "  DEFAULT_FONT_SIZES, DEFAULT_PREFERENCE, FONT_FAMILY_FIELDS, FONT_ROLES, FONT_SIZE_SPECS,\n  fontFamilyVariable, isFontSize, isThemePreference, normalizeFontFamily, sectionFontSizes,\n  THEME_COLOR_SCHEMES, THEME_PALETTES, THEME_PREFERENCE_FIELD, THEME_SETTINGS_NAMESPACE,\n  type FontFamilies, type FontRole, type FontSizes, type ThemePreference, type ThemeSettings,\n} from '../theme-settings.ts'",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/index.ts"],
            "find": "  Object.freeze({ id: 'light', colorScheme: 'light' as const, tokens: Object.freeze({}) }),\n  Object.freeze({ id: 'dark', colorScheme: 'dark' as const, tokens: Object.freeze({}) }),\n])\n\nconst BUILTIN_INSPECT_TOKENS: readonly ThemeTokenInspection[] = Object.freeze([",
            "replace": "  Object.freeze({ id: 'light', colorScheme: 'light' as const, tokens: Object.freeze({}) }),\n  Object.freeze({ id: 'dark', colorScheme: 'dark' as const, tokens: Object.freeze({}) }),\n  ...paletteThemes(),\n])\n\n/** The color themes built in beside light/dark, in THEME_PALETTES order. */\nfunction paletteThemes(): ThemeDefinition[] {\n  return (Object.keys(THEME_PALETTES) as (keyof typeof THEME_PALETTES)[]).map((id) => Object.freeze({\n    id, colorScheme: THEME_COLOR_SCHEMES[id], tokens: Object.freeze({ ...THEME_PALETTES[id] }),\n  }))\n}\n\nconst BUILTIN_INSPECT_TOKENS: readonly ThemeTokenInspection[] = Object.freeze([",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/index.ts"],
            "find": '/**\n * Theme registry and preference owner. `light`/`dark` are built in (the base\n * stylesheets carry both palettes); third-party themes register alias-layer\n * overrides. Reads go through {@link getTheme}; preference writes only\n * through {@link setTheme}; continuous sync only through the `theme/change`\n * event. {@link overrideTokens} stacks partial token layers over the active',
            "replace": '/**\n * Theme registry and preference owner. `light`/`dark` are built in (the base\n * stylesheets carry both palettes), the THEME_PALETTES color themes are built\n * in as alias-layer token tables over them; third-party themes register the\n * same kind of overrides. Reads go through {@link getTheme}; preference writes only\n * through {@link setTheme}; continuous sync only through the `theme/change`\n * event. {@link overrideTokens} stacks partial token layers over the active',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/AppearanceRow.tsx"],
            "find": "/**\n * Appearance preference row registered into the General section item slot\n * (figma 501:30012 'Frame 2117131228'): title + three preference cubes.\n * Registered by this package — the theme feature owns its own settings\n * surface. Selection follows the persisted preference, never the resolved\n * active theme.\n */\nimport clsx from 'clsx'",
            "replace": "/**\n * Appearance preference row registered into the General section item slot\n * (figma 501:30012 'Frame 2117131228'): title + one preference cube per\n * built-in theme. Registered by this package — the theme feature owns its own\n * settings surface. Selection follows the persisted preference, never the\n * resolved active theme.\n */\nimport clsx from 'clsx'",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/AppearanceRow.tsx"],
            "find": "  & PropsLocale<'settings.theme'> & AppearanceRowInjected\n\n/** Cube order and icons (figma 501:30015-30017: Light, Dark, System). */\nconst CUBES: readonly { id: ThemePreference; labelKey: ThemeKey; Icon: typeof IconLightOutlineMedium }[] = [\n  { id: 'light', labelKey: 'appearance.light', Icon: IconLightOutlineMedium },\n  { id: 'dark', labelKey: 'appearance.dark', Icon: IconDarkOutlineMedium },\n  { id: 'system', labelKey: 'appearance.system', Icon: IconFollowsystemOutlineMedium },\n]\n",
            "replace": "  & PropsLocale<'settings.theme'> & AppearanceRowInjected\n\n/** One cube: an outline icon (the base palettes and `system`) or an accent-over-base swatch (a color theme). */\ntype Cube = { id: ThemePreference; labelKey: ThemeKey } & (\n  { Icon: typeof IconLightOutlineMedium } | { swatch: string })\n\n/**\n * Cube order and marks (figma 501:30015-30017: Light, Dark, System). A color\n * theme's swatch is its palette's brand over base: THEME_PALETTES in\n * theme-settings.ts is the color authority, these gradients mirror it.\n */\nconst CUBES: readonly Cube[] = [\n  { id: 'light', labelKey: 'appearance.light', Icon: IconLightOutlineMedium },\n  { id: 'dark', labelKey: 'appearance.dark', Icon: IconDarkOutlineMedium },\n  { id: 'system', labelKey: 'appearance.system', Icon: IconFollowsystemOutlineMedium },\n  { id: 'catppuccin-mocha', labelKey: 'appearance.catppuccin-mocha', swatch: 'linear-gradient(135deg, #89b4fa 50%, #1e1e2e 50%)' },\n  { id: 'solarized-light', labelKey: 'appearance.solarized-light', swatch: 'linear-gradient(135deg, #1e6fa8 50%, #fdf6e3 50%)' },\n  { id: 'ubuntu-dark', labelKey: 'appearance.ubuntu-dark', swatch: 'linear-gradient(135deg, #e95420 50%, #421134 50%)' },\n]\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/AppearanceRow.tsx"],
            "find": '      <div className={css.title}>{t(\'appearance.title\')}</div>\n      <div className={css.cubeRow}>\n        {CUBES.map(({ id, labelKey, Icon }) => (\n          <button\n            key={id}\n            type="button"\n            className={clsx(css.themeCube, preference === id && css.selected)}\n            aria-pressed={preference === id}\n            onClick={() => { setTheme(id) }}\n          >\n            <Icon />\n            {t(labelKey)}\n          </button>\n        ))}',
            "replace": '      <div className={css.title}>{t(\'appearance.title\')}</div>\n      <div className={css.cubeRow}>\n        {CUBES.map((cube) => (\n          <button\n            key={cube.id}\n            type="button"\n            className={clsx(css.themeCube, preference === cube.id && css.selected)}\n            aria-pressed={preference === cube.id}\n            onClick={() => { setTheme(cube.id) }}\n          >\n            {\'swatch\' in cube\n              ? <span className={css.swatch} style={{ background: cube.swatch }} aria-hidden="true" />\n              : <cube.Icon />}\n            {t(cube.labelKey)}\n          </button>\n        ))}',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/AppearanceRow.module.css"],
            "find": "/* Appearance cube (figma '.Selector Cube' 276x82, pad 20/32, centered\n * icon-over-label column, gap 4); flexed down from the figma width so all\n * three sit on one row in the 800 panel, wrapping when narrower. */\n.themeCube {\n  box-sizing: border-box;\n  flex: 1 1 180px;\n  display: flex;\n  flex-direction: column;\n  align-items: center;\n  justify-content: center;\n  gap: 4px;\n  padding: 20px 32px;\n  border: 0.5px solid var(--dsw-alias-border-l4);\n  border-radius: var(--dsw-radius-xl);",
            "replace": "/* Appearance cube (figma '.Selector Cube' 276x82, pad 20/32, centered\n * icon-over-label column, gap 4); flexed down from the figma width so all\n * five sit on one row in the 800 panel, wrapping when narrower. */\n.themeCube {\n  box-sizing: border-box;\n  flex: 1 1 150px;\n  display: flex;\n  flex-direction: column;\n  align-items: center;\n  justify-content: center;\n  gap: 4px;\n  padding: 20px 16px;\n  border: 0.5px solid var(--dsw-alias-border-l4);\n  border-radius: var(--dsw-radius-xl);",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/AppearanceRow.module.css"],
            "find": '}\n\n/* Selected cube: #F5F6F7 fill + #ADB2B8 border (static token — the bluish-400\n * step has no alias-layer name). */',
            "replace": "}\n\n/* Color-theme mark: the palette's accent over its base, sized like the Medium icons. */\n.swatch {\n  width: 24px;\n  height: 24px;\n  border-radius: 8px;\n  border: 0.5px solid var(--dsw-alias-border-l2);\n}\n\n/* Selected cube: #F5F6F7 fill + #ADB2B8 border (static token — the bluish-400\n * step has no alias-layer name). */",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/AppearanceRow.module.css"],
            "find": '}\n\n/* Narrow settings panel: all three cubes share one row instead of wrapping to\n   two. The equal basis and the tighter horizontal padding keep a four-glyph\n   label ("跟随系统") on one line at a 390px viewport. */\n@media (max-width: 767px) {\n  :global(html:not([data-windows-titlebar]):not([data-platform=\'darwin\'])) .themeCube {\n    flex: 1 1 0;\n    padding: 12px 6px;\n  }',
            "replace": '}\n\n/* Narrow settings panel: three cubes per row instead of one per row. The equal\n   basis and the tighter horizontal padding keep a four-glyph label ("跟随系统")\n   on one line at a 390px viewport. */\n@media (max-width: 767px) {\n  :global(html:not([data-windows-titlebar]):not([data-platform=\'darwin\'])) .themeCube {\n    flex: 1 1 28%;\n    padding: 12px 6px;\n  }',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/locales.ts"],
            "find": "  'appearance.dark': '深色',\n  'appearance.system': '跟随系统',\n  'fontSize.text.title': '字号大小',\n  'fontSize.text.description': '仅影响会话内容的字号',",
            "replace": "  'appearance.dark': '深色',\n  'appearance.system': '跟随系统',\n  'appearance.catppuccin-mocha': 'Catppuccin Mocha',\n  'appearance.solarized-light': 'Solarized Light',\n  'appearance.ubuntu-dark': 'Ubuntu Dark',\n  'fontSize.text.title': '字号大小',\n  'fontSize.text.description': '仅影响会话内容的字号',"
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/locales.ts"],
            "find": "  'appearance.dark': 'Dark',\n  'appearance.system': 'System',\n  'fontSize.text.title': 'Font size',\n  'fontSize.text.description': 'Only affects conversation content',",
            "replace": "  'appearance.dark': 'Dark',\n  'appearance.system': 'System',\n  'appearance.catppuccin-mocha': 'Catppuccin Mocha',\n  'appearance.solarized-light': 'Solarized Light',\n  'appearance.ubuntu-dark': 'Ubuntu Dark',\n  'fontSize.text.title': 'Font size',\n  'fontSize.text.description': 'Only affects conversation content',",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/locales.ts"],
            "find": "  'appearance.dark': 'ダーク',\n  'appearance.system': 'システム',\n  'fontSize.text.title': 'フォントサイズ',\n  'fontSize.text.description': '会話コンテンツにのみ適用',",
            "replace": "  'appearance.dark': 'ダーク',\n  'appearance.system': 'システム',\n  'appearance.catppuccin-mocha': 'Catppuccin Mocha',\n  'appearance.solarized-light': 'Solarized Light',\n  'appearance.ubuntu-dark': 'Ubuntu Dark',\n  'fontSize.text.title': 'フォントサイズ',\n  'fontSize.text.description': '会話コンテンツにのみ適用',"
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/locales.ts"],
            "find": "  'appearance.dark': 'Oscuro',\n  'appearance.system': 'Sistema',\n  'fontSize.text.title': 'Tamaño de fuente',\n  'fontSize.text.description': 'Sólo afecta al contenido de la conversación.',",
            "replace": "  'appearance.dark': 'Oscuro',\n  'appearance.system': 'Sistema',\n  'appearance.catppuccin-mocha': 'Catppuccin Mocha',\n  'appearance.solarized-light': 'Solarized Light',\n  'appearance.ubuntu-dark': 'Ubuntu Dark',\n  'fontSize.text.title': 'Tamaño de fuente',\n  'fontSize.text.description': 'Sólo afecta al contenido de la conversación.',"
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/locales.ts"],
            "find": "  'appearance.dark': 'Sombre',\n  'appearance.system': 'Système',\n  'fontSize.text.title': 'Taille de la police',\n  'fontSize.text.description': 'Affecte uniquement le contenu de la conversation',",
            "replace": "  'appearance.dark': 'Sombre',\n  'appearance.system': 'Système',\n  'appearance.catppuccin-mocha': 'Catppuccin Mocha',\n  'appearance.solarized-light': 'Solarized Light',\n  'appearance.ubuntu-dark': 'Ubuntu Dark',\n  'fontSize.text.title': 'Taille de la police',\n  'fontSize.text.description': 'Affecte uniquement le contenu de la conversation',"
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/locales.ts"],
            "find": "  'appearance.dark': 'Dunkel',\n  'appearance.system': 'System',\n  'fontSize.text.title': 'Schriftgröße',\n  'fontSize.text.description': 'Betrifft nur Konversationsinhalte',",
            "replace": "  'appearance.dark': 'Dunkel',\n  'appearance.system': 'System',\n  'appearance.catppuccin-mocha': 'Catppuccin Mocha',\n  'appearance.solarized-light': 'Solarized Light',\n  'appearance.ubuntu-dark': 'Ubuntu Dark',\n  'fontSize.text.title': 'Schriftgröße',\n  'fontSize.text.description': 'Betrifft nur Konversationsinhalte',"
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/locales.ts"],
            "find": "  'appearance.dark': 'Тёмная',\n  'appearance.system': 'Система',\n  'fontSize.text.title': 'Размер шрифта',\n  'fontSize.text.description': 'Влияет только на содержание разговора',",
            "replace": "  'appearance.dark': 'Тёмная',\n  'appearance.system': 'Система',\n  'appearance.catppuccin-mocha': 'Catppuccin Mocha',\n  'appearance.solarized-light': 'Solarized Light',\n  'appearance.ubuntu-dark': 'Ubuntu Dark',\n  'fontSize.text.title': 'Размер шрифта',\n  'fontSize.text.description': 'Влияет только на содержание разговора',"
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["src/client/locales.ts"],
            "find": "  'appearance.dark': 'Escuro',\n  'appearance.system': 'Sistema',\n  'fontSize.text.title': 'Tamanho da fonte',\n  'fontSize.text.description': 'Afeta apenas o conteúdo da conversa',",
            "replace": "  'appearance.dark': 'Escuro',\n  'appearance.system': 'Sistema',\n  'appearance.catppuccin-mocha': 'Catppuccin Mocha',\n  'appearance.solarized-light': 'Solarized Light',\n  'appearance.ubuntu-dark': 'Ubuntu Dark',\n  'fontSize.text.title': 'Tamanho da fonte',\n  'fontSize.text.description': 'Afeta apenas o conteúdo da conversa',"
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\tconst css$3 = ".zWkD9a_group{border-bottom:.5px solid var(--dsw-alias-border-l2);flex-direction:column;gap:8px;padding:16px 0;display:flex}.zWkD9a_title{color:var(--dsw-alias-label-primary);font-size:14px;font-weight:400;line-height:22px}.zWkD9a_cubeRow{flex-wrap:wrap;align-items:stretch;gap:8px;display:flex}.zWkD9a_themeCube{box-sizing:border-box;border:.5px solid var(--dsw-alias-border-l4);border-radius:var(--dsw-radius-xl);font:inherit;color:var(--dsw-alias-label-primary);cursor:pointer;background:0 0;flex-direction:column;flex:180px;justify-content:center;align-items:center;gap:4px;padding:20px 32px;font-size:14px;line-height:22px;display:flex}@media (hover:hover){.zWkD9a_themeCube:hover:not(.zWkD9a_selected){background:var(--dsw-alias-interactive-bg-hover)}}.zWkD9a_selected{background:var(--dsw-alias-bg-module-platform);border-color:var(--dsw-static-neutral-bluish-400)}@media (width<=767px){html:not([data-windows-titlebar]):not([data-platform=darwin]) .zWkD9a_themeCube{flex:1 1 0;padding:12px 6px}}";\n\t\tconst tagId$3 = "@deepseek-ai/dsh-client-ui-theme/AppearanceRow.module.css";\n\t\tif (typeof document !== "undefined" && document.querySelector("style[data-plugin-css=" + JSON.stringify(tagId$3) + "]") === null) {',
            "replace": '\t\tconst css$3 = ".zWkD9a_group{border-bottom:.5px solid var(--dsw-alias-border-l2);flex-direction:column;gap:8px;padding:16px 0;display:flex}.zWkD9a_title{color:var(--dsw-alias-label-primary);font-size:14px;font-weight:400;line-height:22px}.zWkD9a_cubeRow{flex-wrap:wrap;align-items:stretch;gap:8px;display:flex}.zWkD9a_themeCube{box-sizing:border-box;border:.5px solid var(--dsw-alias-border-l4);border-radius:var(--dsw-radius-xl);font:inherit;color:var(--dsw-alias-label-primary);cursor:pointer;background:0 0;flex-direction:column;flex:150px;justify-content:center;align-items:center;gap:4px;padding:20px 16px;font-size:14px;line-height:22px;display:flex}.zWkD9a_swatch{width:24px;height:24px;border:.5px solid var(--dsw-alias-border-l2);border-radius:8px}@media (hover:hover){.zWkD9a_themeCube:hover:not(.zWkD9a_selected){background:var(--dsw-alias-interactive-bg-hover)}}.zWkD9a_selected{background:var(--dsw-alias-bg-module-platform);border-color:var(--dsw-static-neutral-bluish-400)}@media (width<=767px){html:not([data-windows-titlebar]):not([data-platform=darwin]) .zWkD9a_themeCube{flex:1 1 28%;padding:12px 6px}}";\n\t\tconst tagId$3 = "@deepseek-ai/dsh-client-ui-theme/AppearanceRow.module.css";\n\t\tif (typeof document !== "undefined" && document.querySelector("style[data-plugin-css=" + JSON.stringify(tagId$3) + "]") === null) {',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t"group": "zWkD9a_group",\n\t\t\t"selected": "zWkD9a_selected",\n\t\t\t"themeCube": "zWkD9a_themeCube",\n\t\t\t"title": "zWkD9a_title"',
            "replace": '\t\t\t"group": "zWkD9a_group",\n\t\t\t"selected": "zWkD9a_selected",\n\t\t\t"swatch": "zWkD9a_swatch",\n\t\t\t"themeCube": "zWkD9a_themeCube",\n\t\t\t"title": "zWkD9a_title"',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t/**\n\t\t* Appearance preference row registered into the General section item slot\n\t\t* (figma 501:30012 \'Frame 2117131228\'): title + three preference cubes.\n\t\t* Registered by this package — the theme feature owns its own settings\n\t\t* surface. Selection follows the persisted preference, never the resolved\n\t\t* active theme.\n\t\t*/\n\t\t/** Cube order and icons (figma 501:30015-30017: Light, Dark, System). */\n\t\tconst CUBES = [\n\t\t\t{\n\t\t\t\tid: "light",\n\t\t\t\tlabelKey: "appearance.light",\n\t\t\t\tIcon: _deepseek_ai_dsh_client_ui_primitives.IconLightOutlineMedium\n\t\t\t},\n\t\t\t{\n\t\t\t\tid: "dark",\n\t\t\t\tlabelKey: "appearance.dark",\n\t\t\t\tIcon: _deepseek_ai_dsh_client_ui_primitives.IconDarkOutlineMedium\n\t\t\t},\n\t\t\t{\n\t\t\t\tid: "system",\n\t\t\t\tlabelKey: "appearance.system",\n\t\t\t\tIcon: _deepseek_ai_dsh_client_ui_primitives.IconFollowsystemOutlineMedium\n\t\t\t}\n\t\t];\n\t\t/**',
            "replace": '\t\t/**\n\t\t* Appearance preference row registered into the General section item slot\n\t\t* (figma 501:30012 \'Frame 2117131228\'): title + one preference cube per built-in theme.\n\t\t* Registered by this package — the theme feature owns its own settings\n\t\t* surface. Selection follows the persisted preference, never the resolved\n\t\t* active theme.\n\t\t*/\n\t\t/** One cube: an outline icon (the base palettes and `system`) or an accent-over-base swatch (a color theme). */\n\t\t/**\n\t\t * Cube order and marks (figma 501:30015-30017: Light, Dark, System). A color\n\t\t * theme\'s swatch is its palette\'s brand over base: THEME_PALETTES in\n\t\t * theme-settings.ts is the color authority, these gradients mirror it.\n\t\t */\n\t\tconst CUBES = [\n\t\t\t{ id: "light", labelKey: "appearance.light", Icon: _deepseek_ai_dsh_client_ui_primitives.IconLightOutlineMedium },\n\t\t\t{ id: "dark", labelKey: "appearance.dark", Icon: _deepseek_ai_dsh_client_ui_primitives.IconDarkOutlineMedium },\n\t\t\t{ id: "system", labelKey: "appearance.system", Icon: _deepseek_ai_dsh_client_ui_primitives.IconFollowsystemOutlineMedium },\n\t\t\t{ id: "catppuccin-mocha", labelKey: "appearance.catppuccin-mocha", swatch: "linear-gradient(135deg, #89b4fa 50%, #1e1e2e 50%)" },\n\t\t\t{ id: "solarized-light", labelKey: "appearance.solarized-light", swatch: "linear-gradient(135deg, #1e6fa8 50%, #fdf6e3 50%)" },\n\t\t\t{ id: "ubuntu-dark", labelKey: "appearance.ubuntu-dark", swatch: "linear-gradient(135deg, #e95420 50%, #421134 50%)" }\n\t\t];\n\t\t/**'
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t\t}), (0, react_jsx_runtime.jsx)("div", {\n\t\t\t\t\tclassName: AppearanceRow_module_css_default.cubeRow,\n\t\t\t\t\tchildren: CUBES.map(({ id, labelKey, Icon }) => (0, react_jsx_runtime.jsxs)("button", {\n\t\t\t\t\t\ttype: "button",\n\t\t\t\t\t\tclassName: clsx(AppearanceRow_module_css_default.themeCube, preference === id && AppearanceRow_module_css_default.selected),\n\t\t\t\t\t\t"aria-pressed": preference === id,\n\t\t\t\t\t\tonClick: () => {\n\t\t\t\t\t\t\tsetTheme(id);\n\t\t\t\t\t\t},\n\t\t\t\t\t\tchildren: [(0, react_jsx_runtime.jsx)(Icon, {}), t(labelKey)]\n\t\t\t\t\t}, id))\n\t\t\t\t})]\n\t\t\t});',
            "replace": '\t\t\t\t}), (0, react_jsx_runtime.jsx)("div", {\n\t\t\t\t\tclassName: AppearanceRow_module_css_default.cubeRow,\n\t\t\t\t\tchildren: CUBES.map((cube) => (0, react_jsx_runtime.jsxs)("button", {\n\t\t\t\t\t\ttype: "button",\n\t\t\t\t\t\tclassName: clsx(AppearanceRow_module_css_default.themeCube, preference === cube.id && AppearanceRow_module_css_default.selected),\n\t\t\t\t\t\t"aria-pressed": preference === cube.id,\n\t\t\t\t\t\tonClick: () => {\n\t\t\t\t\t\t\tsetTheme(cube.id);\n\t\t\t\t\t\t},\n\t\t\t\t\t\tchildren: ["swatch" in cube ? (0, react_jsx_runtime.jsx)("span", {\n\t\t\t\t\t\t\tclassName: AppearanceRow_module_css_default.swatch,\n\t\t\t\t\t\t\tstyle: {\n\t\t\t\t\t\t\t\tbackground: cube.swatch\n\t\t\t\t\t\t\t},\n\t\t\t\t\t\t\t"aria-hidden": "true"\n\t\t\t\t\t\t}) : (0, react_jsx_runtime.jsx)(cube.Icon, {}), t(cube.labelKey)]\n\t\t\t\t\t}, cube.id))\n\t\t\t\t})]\n\t\t\t});',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t"light",\n\t\t\t"dark",\n\t\t\t"system"\n\t\t];\n\t\t/** Settings namespace owned by the theme plugin. */\n\t\tconst THEME_SETTINGS_NAMESPACE = "ui-theme";',
            "replace": '\t\t\t"light",\n\t\t\t"dark",\n\t\t\t"system",\n\t\t\t"catppuccin-mocha",\n\t\t\t"solarized-light",\n\t\t\t"ubuntu-dark"\n\t\t];\n\t\t/**\n\t\t * Base palette each built-in preference renders on; `system` follows the OS.\n\t\t * The Host boot script and the client registry both read the scheme from here,\n\t\t * never from the id.\n\t\t */\n\t\tconst THEME_COLOR_SCHEMES = {\n\t\t\tlight: "light",\n\t\t\tdark: "dark",\n\t\t\tsystem: "system",\n\t\t\t"catppuccin-mocha": "dark",\n\t\t\t"solarized-light": "light",\n\t\t\t"ubuntu-dark": "dark"\n\t\t};\n\t\t/**\n\t\t * Token tables of the color themes built in beside light/dark, mapped from the\n\t\t * official Catppuccin Mocha, Solarized Light and Ubuntu Yaru swatches onto the\n\t\t * alias sheet; the shiki syntax tokens and the diff colors ride along because the base\n\t\t * sheets key those only on the dark attribute. Solarized Light\'s accent, state\n\t\t * and diff-marker colors sit one step deeper than the official swatches: the\n\t\t * official values are 3.0–3.4:1 on the cream base, under AA for text. Mocha\'s\n\t\t * layer-1 and layer-3 are the base↔surface0↔surface1 midpoints so inputs,\n\t\t * toolbars and nested fields lift as gently as they do on the neutral palettes.\n\t\t * Ubuntu Dark steps the dark→mid→light aubergine line for its surfaces and\n\t\t * lightens the official orange, green and red (HSL +12–25%) where they read as\n\t\t * text; the ink on its orange fills is dark aubergine instead of Yaru\'s white\n\t\t * (5.1:1 against 3.4:1).\n\t\t *\n\t\t * Known limitations (recorded beside the behaviour it owns):\n\t\t *\n\t\t * - The sidebar terminal\'s ANSI 16 colors stay xterm\'s defaults (it follows\n\t\t *   only the resolved background/foreground), as under light/dark.\n\t\t * - `--dsw-static-*` consumers (illustrations, the selected cube\'s border) and\n\t\t *   the sheets\' own `body[data-ds-dark-theme]` rules keep their base values.\n\t\t */\n\t\tconst THEME_PALETTES = Object.freeze({\n\t\t\t/** Catppuccin Mocha: base, mantle and crust surfaces; pastel accents. */\n\t\t\t"catppuccin-mocha": Object.freeze({\n\t\t\t\t"--dsw-alias-bg-base": "#1e1e2e",\n\t\t\t\t"--dsw-alias-bg-layer-1": "#282839",\n\t\t\t\t"--dsw-alias-bg-layer-2": "#313244",\n\t\t\t\t"--dsw-alias-bg-layer-3": "#3b3c4f",\n\t\t\t\t"--dsw-alias-bg-overlay": "#45475a",\n\t\t\t\t"--dsw-alias-bg-module-platform": "#313244",\n\t\t\t\t"--dsw-alias-bg-multi-select": "#181825",\n\t\t\t\t"--dsw-alias-bg-skeleton": "rgba(205, 214, 244, 0.08)",\n\t\t\t\t"--dsw-alias-border-inverted": "rgba(205, 214, 244, 0.06)",\n\t\t\t\t"--dsw-alias-border-inverted2": "rgba(205, 214, 244, 0.08)",\n\t\t\t\t"--dsw-alias-border-l1": "rgba(205, 214, 244, 0.06)",\n\t\t\t\t"--dsw-alias-border-l2-darkmode-thin": "rgba(205, 214, 244, 0.06)",\n\t\t\t\t"--dsw-alias-border-l2": "rgba(205, 214, 244, 0.12)",\n\t\t\t\t"--dsw-alias-border-l3": "rgba(205, 214, 244, 0.16)",\n\t\t\t\t"--dsw-alias-border-l4": "rgba(205, 214, 244, 0.20)",\n\t\t\t\t"--dsw-alias-brand-primary": "#89b4fa",\n\t\t\t\t"--dsw-alias-brand-primary-new-colorprimary-new-color": "#89b4fa",\n\t\t\t\t"--dsw-alias-brand-text": "#cdd6f4",\n\t\t\t\t"--dsw-alias-button-contrast-fill": "#cdd6f4",\n\t\t\t\t"--dsw-alias-button-elevated-fill": "#313244",\n\t\t\t\t"--dsw-alias-button-floating-fill": "#181825",\n\t\t\t\t"--dsw-alias-button-floating-hover": "#313244",\n\t\t\t\t"--dsw-alias-button-ghost-active-border": "#585b70",\n\t\t\t\t"--dsw-alias-button-ghost-active-fill": "#313244",\n\t\t\t\t"--dsw-alias-button-ghost-active-hover": "#45475a",\n\t\t\t\t"--dsw-alias-button-info-fill": "#74c7ec",\n\t\t\t\t"--dsw-alias-button-info-hover": "#89dceb",\n\t\t\t\t"--dsw-alias-button-primary-dimmed": "#45475a",\n\t\t\t\t"--dsw-alias-button-primary-hover": "#9bbffb",\n\t\t\t\t"--dsw-alias-interactive-bg-active": "rgba(205, 214, 244, 0.14)",\n\t\t\t\t"--dsw-alias-interactive-bg-hover-accent": "rgba(205, 214, 244, 0.24)",\n\t\t\t\t"--dsw-alias-interactive-bg-hover-danger": "rgba(243, 139, 168, 0.15)",\n\t\t\t\t"--dsw-alias-interactive-bg-hover-solid": "#313244",\n\t\t\t\t"--dsw-alias-interactive-bg-hover": "rgba(205, 214, 244, 0.08)",\n\t\t\t\t"--dsw-alias-label-caption": "#7f849c",\n\t\t\t\t"--dsw-alias-label-deep-diving": "#b4befe",\n\t\t\t\t"--dsw-alias-label-deep-diving-shimmer": "rgba(180, 190, 254, 0.35)",\n\t\t\t\t"--dsw-alias-label-dimmed": "#585b70",\n\t\t\t\t"--dsw-alias-label-primary-bluish": "#89b4fa",\n\t\t\t\t"--dsw-alias-label-primary-dimmed": "#bac2de",\n\t\t\t\t"--dsw-alias-label-primary-foreground": "#1e1e2e",\n\t\t\t\t"--dsw-alias-label-primary-inverted": "#1e1e2e",\n\t\t\t\t"--dsw-alias-label-primary": "#cdd6f4",\n\t\t\t\t"--dsw-alias-label-secondary": "#a6adc8",\n\t\t\t\t"--dsw-alias-label-shimmer": "rgba(205, 214, 244, 0.3)",\n\t\t\t\t"--dsw-alias-label-tertiary": "#7f849c",\n\t\t\t\t"--dsw-alias-link": "#89b4fa",\n\t\t\t\t"--dsw-alias-markdown-citation": "#313244",\n\t\t\t\t"--dsw-alias-markdown-code-block-banner": "#11111b",\n\t\t\t\t"--dsw-alias-markdown-code-block": "#181825",\n\t\t\t\t"--dsw-alias-markdown-code-segment-selected": "#313244",\n\t\t\t\t"--dsw-alias-markdown-code-segment-unselected": "#181825",\n\t\t\t\t"--dsw-alias-markdown-inline-code": "#313244",\n\t\t\t\t"--dsw-alias-markdown-placeholder": "#313244",\n\t\t\t\t"--dsw-alias-markdown-tag": "#313244",\n\t\t\t\t"--dsw-alias-scrollbar-bg-l1": "#313244",\n\t\t\t\t"--dsw-alias-scrollbar-bg-l2": "#45475a",\n\t\t\t\t"--dsw-alias-scrollbar-hover-l1": "#45475a",\n\t\t\t\t"--dsw-alias-scrollbar-hover-l2": "#585b70",\n\t\t\t\t"--dsw-alias-state-business-primary": "#89b4fa",\n\t\t\t\t"--dsw-alias-state-business-tertiary": "rgba(137, 180, 250, 0.16)",\n\t\t\t\t"--dsw-alias-code-diff-added": "rgba(166, 227, 161, 0.12)",\n\t\t\t\t"--dsw-alias-code-diff-deleted": "rgba(243, 139, 168, 0.12)",\n\t\t\t\t"--dsw-alias-file-diff-added-bg": "rgb(38 48 44)",\n\t\t\t\t"--dsw-alias-file-diff-added-gutter": "rgb(30 38 36)",\n\t\t\t\t"--dsw-alias-file-diff-added-marker": "#a6e3a1",\n\t\t\t\t"--dsw-alias-file-diff-deleted-bg": "rgb(54 38 48)",\n\t\t\t\t"--dsw-alias-file-diff-deleted-gutter": "rgb(44 30 40)",\n\t\t\t\t"--dsw-alias-file-diff-deleted-marker": "#f38ba8",\n\t\t\t\t"--dsw-alias-state-done-primary": "#cba6f7",\n\t\t\t\t"--dsw-alias-state-error-primary": "#f38ba8",\n\t\t\t\t"--dsw-alias-state-error-secondary": "#f38ba8",\n\t\t\t\t"--dsw-alias-state-idle-primary": "#6c7086",\n\t\t\t\t"--dsw-alias-state-success-primary": "#a6e3a1",\n\t\t\t\t"--dsw-alias-state-success-secondary": "#a6e3a1",\n\t\t\t\t"--dsw-alias-state-success-tertiary": "rgba(166, 227, 161, 0.15)",\n\t\t\t\t"--dsw-alias-state-warn-label": "#f9e2af",\n\t\t\t\t"--dsw-alias-state-warn-primary": "#f9e2af",\n\t\t\t\t"--dsw-alias-state-warn-secondary": "#f9e2af",\n\t\t\t\t"--dsw-alias-state-warn-tertiary": "rgba(249, 226, 175, 0.15)",\n\t\t\t\t"--dsw-alias-switch-thumb": "#a6adc8",\n\t\t\t\t"--dsw-alias-toast-bg": "#45475a",\n\t\t\t\t"--dsw-alias-toast-label": "#cdd6f4",\n\t\t\t\t"--dsw-alias-tooltip-bg": "#45475a",\n\t\t\t\t"--dsw-menu-surface-fill": "rgba(49, 50, 68, 0.72)",\n\t\t\t\t"--dsw-alias-menu-group-header-fill": "rgba(49, 50, 68, 0.94)",\n\t\t\t\t"--dsw-specific-bubble-highlight": "#45475a",\n\t\t\t\t"--dsw-specific-bubble": "#313244",\n\t\t\t\t"--dsw-specific-input-major": "#181825",\n\t\t\t\t"--dsw-specific-login-input": "#11111b",\n\t\t\t\t"--dsw-specific-selector": "#313244",\n\t\t\t\t"--dsw-specific-sidebar-fill": "#181825",\n\t\t\t\t"--dsw-specific-sidebar-nav-item-active-accent": "#313244",\n\t\t\t\t"--dsw-specific-sidebar-nav-item-active": "#313244",\n\t\t\t\t"--dsw-specific-tip": "#313244",\n\t\t\t\t"--dsw-specific-menu": "rgba(49, 50, 68, 0.94)",\n\t\t\t\t"--dsw-alias-label-document-preview": "#a6adc8",\n\t\t\t\t"--shiki-token-constant": "#fab387",\n\t\t\t\t"--shiki-token-string": "#a6e3a1",\n\t\t\t\t"--shiki-token-comment": "#6c7086",\n\t\t\t\t"--shiki-token-keyword": "#cba6f7",\n\t\t\t\t"--shiki-token-parameter": "#eba0ac",\n\t\t\t\t"--shiki-token-function": "#89b4fa",\n\t\t\t\t"--shiki-token-string-expression": "#94e2d5",\n\t\t\t\t"--shiki-token-punctuation": "#9399b2",\n\t\t\t\t"--shiki-token-link": "#89b4fa",\n\t\t\t}),\n\t\t\t/** Solarized Light: base3 canvas and base2 panels; accent and markers deepened one step for AA. */\n\t\t\t"solarized-light": Object.freeze({\n\t\t\t\t"--dsw-alias-bg-base": "#fdf6e3",\n\t\t\t\t"--dsw-alias-bg-layer-1": "#fdf6e3",\n\t\t\t\t"--dsw-alias-bg-layer-2": "#fdf6e3",\n\t\t\t\t"--dsw-alias-bg-layer-3": "#fdf6e3",\n\t\t\t\t"--dsw-alias-bg-overlay": "#eee8d5",\n\t\t\t\t"--dsw-alias-bg-module-platform": "#eee8d5",\n\t\t\t\t"--dsw-alias-bg-multi-select": "#eee8d5",\n\t\t\t\t"--dsw-alias-bg-skeleton": "rgba(7, 54, 66, 0.05)",\n\t\t\t\t"--dsw-alias-border-l1": "rgba(7, 54, 66, 0.06)",\n\t\t\t\t"--dsw-alias-border-l2-darkmode-thin": "rgba(7, 54, 66, 0.10)",\n\t\t\t\t"--dsw-alias-border-l2": "rgba(7, 54, 66, 0.14)",\n\t\t\t\t"--dsw-alias-border-l3": "rgba(7, 54, 66, 0.18)",\n\t\t\t\t"--dsw-alias-border-l4": "rgba(7, 54, 66, 0.22)",\n\t\t\t\t"--dsw-alias-brand-primary": "#1e6fa8",\n\t\t\t\t"--dsw-alias-brand-primary-new-colorprimary-new-color": "#1e6fa8",\n\t\t\t\t"--dsw-alias-brand-text": "#073642",\n\t\t\t\t"--dsw-alias-button-contrast-fill": "#586e75",\n\t\t\t\t"--dsw-alias-button-elevated-fill": "#fdf6e3",\n\t\t\t\t"--dsw-alias-button-floating-fill": "#fdf6e3",\n\t\t\t\t"--dsw-alias-button-floating-hover": "#eee8d5",\n\t\t\t\t"--dsw-alias-button-ghost-active-border": "#93a1a1",\n\t\t\t\t"--dsw-alias-button-ghost-active-fill": "#e3ddc8",\n\t\t\t\t"--dsw-alias-button-ghost-active-hover": "#ddd6c1",\n\t\t\t\t"--dsw-alias-button-info-fill": "#1e6fa8",\n\t\t\t\t"--dsw-alias-button-info-hover": "#4085b5",\n\t\t\t\t"--dsw-alias-button-primary-dimmed": "#e3ddc8",\n\t\t\t\t"--dsw-alias-button-primary-hover": "#4085b5",\n\t\t\t\t"--dsw-alias-interactive-bg-active": "rgba(7, 54, 66, 0.10)",\n\t\t\t\t"--dsw-alias-interactive-bg-hover-accent": "rgba(30, 111, 168, 0.14)",\n\t\t\t\t"--dsw-alias-interactive-bg-hover-danger": "rgba(220, 50, 47, 0.08)",\n\t\t\t\t"--dsw-alias-interactive-bg-hover-solid": "#eee8d5",\n\t\t\t\t"--dsw-alias-interactive-bg-hover": "rgba(7, 54, 66, 0.06)",\n\t\t\t\t"--dsw-alias-label-caption": "#657b83",\n\t\t\t\t"--dsw-alias-label-deep-diving": "#1e6fa8",\n\t\t\t\t"--dsw-alias-label-deep-diving-shimmer": "rgba(30, 111, 168, 0.3)",\n\t\t\t\t"--dsw-alias-label-dimmed": "#93a1a1",\n\t\t\t\t"--dsw-alias-label-primary-bluish": "#1e6fa8",\n\t\t\t\t"--dsw-alias-label-primary-dimmed": "#073642",\n\t\t\t\t"--dsw-alias-label-primary-foreground": "#fdf6e3",\n\t\t\t\t"--dsw-alias-label-primary-inverted": "#fdf6e3",\n\t\t\t\t"--dsw-alias-label-primary": "#073642",\n\t\t\t\t"--dsw-alias-label-secondary": "#586e75",\n\t\t\t\t"--dsw-alias-label-shimmer": "rgba(7, 54, 66, 0.3)",\n\t\t\t\t"--dsw-alias-label-tertiary": "#657b83",\n\t\t\t\t"--dsw-alias-link": "#1e6fa8",\n\t\t\t\t"--dsw-alias-markdown-citation": "#e3ddc8",\n\t\t\t\t"--dsw-alias-markdown-code-block-banner": "#e8e2cf",\n\t\t\t\t"--dsw-alias-markdown-code-block": "#eee8d5",\n\t\t\t\t"--dsw-alias-markdown-code-segment-selected": "#fdf6e3",\n\t\t\t\t"--dsw-alias-markdown-code-segment-unselected": "#e8e2cf",\n\t\t\t\t"--dsw-alias-markdown-inline-code": "#eee8d5",\n\t\t\t\t"--dsw-alias-markdown-placeholder": "#eee8d5",\n\t\t\t\t"--dsw-alias-markdown-tag": "#e8e2cf",\n\t\t\t\t"--dsw-alias-scrollbar-bg-l1": "#ddd6c1",\n\t\t\t\t"--dsw-alias-scrollbar-bg-l2": "#ddd6c1",\n\t\t\t\t"--dsw-alias-scrollbar-hover-l1": "#c9c1a8",\n\t\t\t\t"--dsw-alias-scrollbar-hover-l2": "#c9c1a8",\n\t\t\t\t"--dsw-alias-state-business-primary": "#1e6fa8",\n\t\t\t\t"--dsw-alias-state-business-tertiary": "#dbe7ec",\n\t\t\t\t"--dsw-alias-code-diff-added": "rgba(133, 153, 0, 0.16)",\n\t\t\t\t"--dsw-alias-code-diff-deleted": "rgba(220, 50, 47, 0.12)",\n\t\t\t\t"--dsw-alias-file-diff-added-bg": "rgb(231 229 186)",\n\t\t\t\t"--dsw-alias-file-diff-added-gutter": "rgb(241 237 205)",\n\t\t\t\t"--dsw-alias-file-diff-added-marker": "#667600",\n\t\t\t\t"--dsw-alias-file-diff-deleted-bg": "rgb(249 222 205)",\n\t\t\t\t"--dsw-alias-file-diff-deleted-gutter": "rgb(251 234 218)",\n\t\t\t\t"--dsw-alias-file-diff-deleted-marker": "#c9302c",\n\t\t\t\t"--dsw-alias-state-done-primary": "#6c71c4",\n\t\t\t\t"--dsw-alias-state-error-primary": "#c9302c",\n\t\t\t\t"--dsw-alias-state-error-secondary": "#c9302c",\n\t\t\t\t"--dsw-alias-state-idle-primary": "#93a1a1",\n\t\t\t\t"--dsw-alias-state-success-primary": "#667600",\n\t\t\t\t"--dsw-alias-state-success-secondary": "#667600",\n\t\t\t\t"--dsw-alias-state-success-tertiary": "#e3e7cc",\n\t\t\t\t"--dsw-alias-state-warn-label": "#8a6800",\n\t\t\t\t"--dsw-alias-state-warn-primary": "#a07800",\n\t\t\t\t"--dsw-alias-state-warn-secondary": "#a07800",\n\t\t\t\t"--dsw-alias-state-warn-tertiary": "#efe6c4",\n\t\t\t\t"--dsw-alias-switch-thumb": "#fdf6e3",\n\t\t\t\t"--dsw-alias-toast-bg": "#073642",\n\t\t\t\t"--dsw-alias-toast-label": "#fdf6e3",\n\t\t\t\t"--dsw-alias-tooltip-bg": "#073642",\n\t\t\t\t"--dsw-menu-surface-fill": "rgba(253, 246, 227, 0.86)",\n\t\t\t\t"--dsw-alias-menu-group-header-fill": "rgba(238, 232, 213, 0.94)",\n\t\t\t\t"--dsw-specific-bubble-highlight": "#e3ddc8",\n\t\t\t\t"--dsw-specific-bubble": "#eee8d5",\n\t\t\t\t"--dsw-specific-input-major": "#fdf6e3",\n\t\t\t\t"--dsw-specific-login-input": "#eee8d5",\n\t\t\t\t"--dsw-specific-selector": "#eee8d5",\n\t\t\t\t"--dsw-specific-sidebar-fill": "#eee8d5",\n\t\t\t\t"--dsw-specific-sidebar-nav-item-active-accent": "#d8e6e3",\n\t\t\t\t"--dsw-specific-sidebar-nav-item-active": "#e3ddc8",\n\t\t\t\t"--dsw-specific-tip": "#eee8d5",\n\t\t\t\t"--dsw-specific-menu": "rgba(238, 232, 213, 0.94)",\n\t\t\t\t"--dsw-alias-label-document-preview": "#586e75",\n\t\t\t\t"--shiki-token-constant": "#d33682",\n\t\t\t\t"--shiki-token-string": "#2aa198",\n\t\t\t\t"--shiki-token-comment": "#93a1a1",\n\t\t\t\t"--shiki-token-keyword": "#859900",\n\t\t\t\t"--shiki-token-parameter": "#cb4b16",\n\t\t\t\t"--shiki-token-function": "#268bd2",\n\t\t\t\t"--shiki-token-string-expression": "#2aa198",\n\t\t\t\t"--shiki-token-punctuation": "#586e75",\n\t\t\t\t"--shiki-token-link": "#1e6fa8",\n\t\t\t}),\n\t\t\t/** Ubuntu Dark: the Yaru aubergine surface line under Ubuntu orange; accent text lightened for AA. */\n\t\t\t"ubuntu-dark": Object.freeze({\n\t\t\t\t"--dsw-alias-bg-base": "#421134",\n\t\t\t\t"--dsw-alias-bg-layer-1": "#4e1a40",\n\t\t\t\t"--dsw-alias-bg-layer-2": "#572149",\n\t\t\t\t"--dsw-alias-bg-layer-3": "#5e2750",\n\t\t\t\t"--dsw-alias-bg-overlay": "#77216f",\n\t\t\t\t"--dsw-alias-bg-module-platform": "#572149",\n\t\t\t\t"--dsw-alias-bg-multi-select": "#38092a",\n\t\t\t\t"--dsw-alias-bg-skeleton": "rgba(247, 247, 247, 0.08)",\n\t\t\t\t"--dsw-alias-border-inverted": "rgba(247, 247, 247, 0.06)",\n\t\t\t\t"--dsw-alias-border-inverted2": "rgba(247, 247, 247, 0.08)",\n\t\t\t\t"--dsw-alias-border-l1": "rgba(247, 247, 247, 0.06)",\n\t\t\t\t"--dsw-alias-border-l2-darkmode-thin": "rgba(247, 247, 247, 0.06)",\n\t\t\t\t"--dsw-alias-border-l2": "rgba(247, 247, 247, 0.12)",\n\t\t\t\t"--dsw-alias-border-l3": "rgba(247, 247, 247, 0.16)",\n\t\t\t\t"--dsw-alias-border-l4": "rgba(247, 247, 247, 0.20)",\n\t\t\t\t"--dsw-alias-brand-primary": "#e95420",\n\t\t\t\t"--dsw-alias-brand-primary-new-colorprimary-new-color": "#e95420",\n\t\t\t\t"--dsw-alias-brand-text": "#f7f7f7",\n\t\t\t\t"--dsw-alias-button-contrast-fill": "#f7f7f7",\n\t\t\t\t"--dsw-alias-button-elevated-fill": "#572149",\n\t\t\t\t"--dsw-alias-button-floating-fill": "#38092a",\n\t\t\t\t"--dsw-alias-button-floating-hover": "#572149",\n\t\t\t\t"--dsw-alias-button-ghost-active-border": "#873b80",\n\t\t\t\t"--dsw-alias-button-ghost-active-fill": "#572149",\n\t\t\t\t"--dsw-alias-button-ghost-active-hover": "#77216f",\n\t\t\t\t"--dsw-alias-button-info-fill": "#007aa6",\n\t\t\t\t"--dsw-alias-button-info-hover": "#0098cf",\n\t\t\t\t"--dsw-alias-button-primary-dimmed": "#77216f",\n\t\t\t\t"--dsw-alias-button-primary-hover": "#f08966",\n\t\t\t\t"--dsw-alias-interactive-bg-active": "rgba(247, 247, 247, 0.14)",\n\t\t\t\t"--dsw-alias-interactive-bg-hover-accent": "rgba(247, 247, 247, 0.24)",\n\t\t\t\t"--dsw-alias-interactive-bg-hover-danger": "rgba(239, 110, 125, 0.15)",\n\t\t\t\t"--dsw-alias-interactive-bg-hover-solid": "#572149",\n\t\t\t\t"--dsw-alias-interactive-bg-hover": "rgba(247, 247, 247, 0.08)",\n\t\t\t\t"--dsw-alias-label-caption": "#b181ac",\n\t\t\t\t"--dsw-alias-label-deep-diving": "#c6a7c4",\n\t\t\t\t"--dsw-alias-label-deep-diving-shimmer": "rgba(198, 167, 196, 0.35)",\n\t\t\t\t"--dsw-alias-label-dimmed": "#873b80",\n\t\t\t\t"--dsw-alias-label-primary-bluish": "#ee7f58",\n\t\t\t\t"--dsw-alias-label-primary-dimmed": "#d4bdd2",\n\t\t\t\t"--dsw-alias-label-primary-foreground": "#2c001e",\n\t\t\t\t"--dsw-alias-label-primary-inverted": "#2c001e",\n\t\t\t\t"--dsw-alias-label-primary": "#f7f7f7",\n\t\t\t\t"--dsw-alias-label-secondary": "#c7a7c4",\n\t\t\t\t"--dsw-alias-label-shimmer": "rgba(247, 247, 247, 0.3)",\n\t\t\t\t"--dsw-alias-label-tertiary": "#b181ac",\n\t\t\t\t"--dsw-alias-link": "#ee7f58",\n\t\t\t\t"--dsw-alias-markdown-citation": "#572149",\n\t\t\t\t"--dsw-alias-markdown-code-block-banner": "#2c001e",\n\t\t\t\t"--dsw-alias-markdown-code-block": "#38092a",\n\t\t\t\t"--dsw-alias-markdown-code-segment-selected": "#572149",\n\t\t\t\t"--dsw-alias-markdown-code-segment-unselected": "#38092a",\n\t\t\t\t"--dsw-alias-markdown-inline-code": "#572149",\n\t\t\t\t"--dsw-alias-markdown-placeholder": "#572149",\n\t\t\t\t"--dsw-alias-markdown-tag": "#572149",\n\t\t\t\t"--dsw-alias-scrollbar-bg-l1": "#572149",\n\t\t\t\t"--dsw-alias-scrollbar-bg-l2": "#77216f",\n\t\t\t\t"--dsw-alias-scrollbar-hover-l1": "#77216f",\n\t\t\t\t"--dsw-alias-scrollbar-hover-l2": "#873b80",\n\t\t\t\t"--dsw-alias-state-business-primary": "#ee7f58",\n\t\t\t\t"--dsw-alias-state-business-tertiary": "rgba(238, 127, 88, 0.16)",\n\t\t\t\t"--dsw-alias-code-diff-added": "rgba(20, 187, 45, 0.12)",\n\t\t\t\t"--dsw-alias-code-diff-deleted": "rgba(239, 110, 125, 0.12)",\n\t\t\t\t"--dsw-alias-file-diff-added-bg": "rgb(52 68 50)",\n\t\t\t\t"--dsw-alias-file-diff-added-gutter": "rgb(41 53 39)",\n\t\t\t\t"--dsw-alias-file-diff-added-marker": "#14bb2d",\n\t\t\t\t"--dsw-alias-file-diff-deleted-bg": "rgb(118 45 74)",\n\t\t\t\t"--dsw-alias-file-diff-deleted-gutter": "rgb(92 35 58)",\n\t\t\t\t"--dsw-alias-file-diff-deleted-marker": "#ef6e7d",\n\t\t\t\t"--dsw-alias-state-done-primary": "#ac7daa",\n\t\t\t\t"--dsw-alias-state-error-primary": "#ef6e7d",\n\t\t\t\t"--dsw-alias-state-error-secondary": "#ef6e7d",\n\t\t\t\t"--dsw-alias-state-idle-primary": "#836b80",\n\t\t\t\t"--dsw-alias-state-success-primary": "#14bb2d",\n\t\t\t\t"--dsw-alias-state-success-secondary": "#14bb2d",\n\t\t\t\t"--dsw-alias-state-success-tertiary": "rgba(20, 187, 45, 0.15)",\n\t\t\t\t"--dsw-alias-state-warn-label": "#f99b11",\n\t\t\t\t"--dsw-alias-state-warn-primary": "#f99b11",\n\t\t\t\t"--dsw-alias-state-warn-secondary": "#f99b11",\n\t\t\t\t"--dsw-alias-state-warn-tertiary": "rgba(249, 155, 17, 0.15)",\n\t\t\t\t"--dsw-alias-switch-thumb": "#c7a7c4",\n\t\t\t\t"--dsw-alias-toast-bg": "#77216f",\n\t\t\t\t"--dsw-alias-toast-label": "#f7f7f7",\n\t\t\t\t"--dsw-alias-tooltip-bg": "#77216f",\n\t\t\t\t"--dsw-menu-surface-fill": "rgba(87, 33, 73, 0.72)",\n\t\t\t\t"--dsw-alias-menu-group-header-fill": "rgba(87, 33, 73, 0.94)",\n\t\t\t\t"--dsw-specific-bubble-highlight": "#77216f",\n\t\t\t\t"--dsw-specific-bubble": "#572149",\n\t\t\t\t"--dsw-specific-input-major": "#38092a",\n\t\t\t\t"--dsw-specific-login-input": "#2c001e",\n\t\t\t\t"--dsw-specific-selector": "#572149",\n\t\t\t\t"--dsw-specific-sidebar-fill": "#38092a",\n\t\t\t\t"--dsw-specific-sidebar-nav-item-active-accent": "#572149",\n\t\t\t\t"--dsw-specific-sidebar-nav-item-active": "#572149",\n\t\t\t\t"--dsw-specific-tip": "#572149",\n\t\t\t\t"--dsw-specific-menu": "rgba(87, 33, 73, 0.94)",\n\t\t\t\t"--dsw-alias-label-document-preview": "#c7a7c4",\n\t\t\t\t"--shiki-token-constant": "#f99b11",\n\t\t\t\t"--shiki-token-string": "#14bb2d",\n\t\t\t\t"--shiki-token-comment": "#878787",\n\t\t\t\t"--shiki-token-keyword": "#ee7f58",\n\t\t\t\t"--shiki-token-parameter": "#b992b7",\n\t\t\t\t"--shiki-token-function": "#19b6ee",\n\t\t\t\t"--shiki-token-string-expression": "#48c5f2",\n\t\t\t\t"--shiki-token-punctuation": "#aea79f",\n\t\t\t\t"--shiki-token-link": "#ee7f58",\n\t\t\t})\n\t\t});\n\t\t/** Settings namespace owned by the theme plugin. */\n\t\tconst THEME_SETTINGS_NAMESPACE = "ui-theme";'
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t"appearance.dark": "深色",\n\t\t\t"appearance.system": "跟随系统",\n\t\t\t"fontSize.text.title": "字号大小",\n\t\t\t"fontSize.text.description": "仅影响会话内容的字号",',
            "replace": '\t\t\t"appearance.dark": "深色",\n\t\t\t"appearance.system": "跟随系统",\n\t\t\t"appearance.catppuccin-mocha": "Catppuccin Mocha",\n\t\t\t"appearance.solarized-light": "Solarized Light",\n\t\t\t"appearance.ubuntu-dark": "Ubuntu Dark",\n\t\t\t"fontSize.text.title": "字号大小",\n\t\t\t"fontSize.text.description": "仅影响会话内容的字号",'
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t"appearance.dark": "Dark",\n\t\t\t"appearance.system": "System",\n\t\t\t"fontSize.text.title": "Font size",\n\t\t\t"fontSize.text.description": "Only affects conversation content",',
            "replace": '\t\t\t"appearance.dark": "Dark",\n\t\t\t"appearance.system": "System",\n\t\t\t"appearance.catppuccin-mocha": "Catppuccin Mocha",\n\t\t\t"appearance.solarized-light": "Solarized Light",\n\t\t\t"appearance.ubuntu-dark": "Ubuntu Dark",\n\t\t\t"fontSize.text.title": "Font size",\n\t\t\t"fontSize.text.description": "Only affects conversation content",',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t"appearance.dark": "ダーク",\n\t\t\t"appearance.system": "システム",\n\t\t\t"fontSize.text.title": "フォントサイズ",\n\t\t\t"fontSize.text.description": "会話コンテンツにのみ適用",',
            "replace": '\t\t\t"appearance.dark": "ダーク",\n\t\t\t"appearance.system": "システム",\n\t\t\t"appearance.catppuccin-mocha": "Catppuccin Mocha",\n\t\t\t"appearance.solarized-light": "Solarized Light",\n\t\t\t"appearance.ubuntu-dark": "Ubuntu Dark",\n\t\t\t"fontSize.text.title": "フォントサイズ",\n\t\t\t"fontSize.text.description": "会話コンテンツにのみ適用",'
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t"appearance.dark": "Oscuro",\n\t\t\t"appearance.system": "Sistema",\n\t\t\t"fontSize.text.title": "Tamaño de fuente",\n\t\t\t"fontSize.text.description": "Sólo afecta al contenido de la conversación.",',
            "replace": '\t\t\t"appearance.dark": "Oscuro",\n\t\t\t"appearance.system": "Sistema",\n\t\t\t"appearance.catppuccin-mocha": "Catppuccin Mocha",\n\t\t\t"appearance.solarized-light": "Solarized Light",\n\t\t\t"appearance.ubuntu-dark": "Ubuntu Dark",\n\t\t\t"fontSize.text.title": "Tamaño de fuente",\n\t\t\t"fontSize.text.description": "Sólo afecta al contenido de la conversación.",'
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t"appearance.dark": "Sombre",\n\t\t\t"appearance.system": "Système",\n\t\t\t"fontSize.text.title": "Taille de la police",\n\t\t\t"fontSize.text.description": "Affecte uniquement le contenu de la conversation",',
            "replace": '\t\t\t"appearance.dark": "Sombre",\n\t\t\t"appearance.system": "Système",\n\t\t\t"appearance.catppuccin-mocha": "Catppuccin Mocha",\n\t\t\t"appearance.solarized-light": "Solarized Light",\n\t\t\t"appearance.ubuntu-dark": "Ubuntu Dark",\n\t\t\t"fontSize.text.title": "Taille de la police",\n\t\t\t"fontSize.text.description": "Affecte uniquement le contenu de la conversation",'
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t"appearance.dark": "Dunkel",\n\t\t\t"appearance.system": "System",\n\t\t\t"fontSize.text.title": "Schriftgröße",\n\t\t\t"fontSize.text.description": "Betrifft nur Konversationsinhalte",',
            "replace": '\t\t\t"appearance.dark": "Dunkel",\n\t\t\t"appearance.system": "System",\n\t\t\t"appearance.catppuccin-mocha": "Catppuccin Mocha",\n\t\t\t"appearance.solarized-light": "Solarized Light",\n\t\t\t"appearance.ubuntu-dark": "Ubuntu Dark",\n\t\t\t"fontSize.text.title": "Schriftgröße",\n\t\t\t"fontSize.text.description": "Betrifft nur Konversationsinhalte",'
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t"appearance.dark": "Тёмная",\n\t\t\t"appearance.system": "Система",\n\t\t\t"fontSize.text.title": "Размер шрифта",\n\t\t\t"fontSize.text.description": "Влияет только на содержание разговора",',
            "replace": '\t\t\t"appearance.dark": "Тёмная",\n\t\t\t"appearance.system": "Система",\n\t\t\t"appearance.catppuccin-mocha": "Catppuccin Mocha",\n\t\t\t"appearance.solarized-light": "Solarized Light",\n\t\t\t"appearance.ubuntu-dark": "Ubuntu Dark",\n\t\t\t"fontSize.text.title": "Размер шрифта",\n\t\t\t"fontSize.text.description": "Влияет только на содержание разговора",'
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t\t"appearance.dark": "Escuro",\n\t\t\t"appearance.system": "Sistema",\n\t\t\t"fontSize.text.title": "Tamanho da fonte",\n\t\t\t"fontSize.text.description": "Afeta apenas o conteúdo da conversa",',
            "replace": '\t\t\t"appearance.dark": "Escuro",\n\t\t\t"appearance.system": "Sistema",\n\t\t\t"appearance.catppuccin-mocha": "Catppuccin Mocha",\n\t\t\t"appearance.solarized-light": "Solarized Light",\n\t\t\t"appearance.ubuntu-dark": "Ubuntu Dark",\n\t\t\t"fontSize.text.title": "Tamanho da fonte",\n\t\t\t"fontSize.text.description": "Afeta apenas o conteúdo da conversa",'
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/client.js"],
            "find": '\t\t/** Namespace owning this feature\'s settings-row copy. */\n\t\tconst SETTINGS_NS = "settings.theme";\n\t\tconst BUILTIN_THEMES = Object.freeze([Object.freeze({\n\t\t\tid: "light",\n\t\t\tcolorScheme: "light",\n\t\t\ttokens: Object.freeze({})\n\t\t}), Object.freeze({\n\t\t\tid: "dark",\n\t\t\tcolorScheme: "dark",\n\t\t\ttokens: Object.freeze({})\n\t\t})]);\n\t\tconst BUILTIN_INSPECT_TOKENS = Object.freeze([\n\t\t\t{',
            "replace": '\t\t/** Namespace owning this feature\'s settings-row copy. */\n\t\tconst SETTINGS_NS = "settings.theme";\n\t\tconst BUILTIN_THEMES = Object.freeze([\n\t\t\tObject.freeze({\n\t\t\t\tid: "light",\n\t\t\t\tcolorScheme: "light",\n\t\t\t\ttokens: Object.freeze({})\n\t\t\t}),\n\t\t\tObject.freeze({\n\t\t\t\tid: "dark",\n\t\t\t\tcolorScheme: "dark",\n\t\t\t\ttokens: Object.freeze({})\n\t\t\t}),\n\t\t\t...paletteThemes()\n\t\t]);\n\t\t/** The color themes built in beside light/dark, in THEME_PALETTES order. */\n\t\tfunction paletteThemes() {\n\t\t\treturn Object.keys(THEME_PALETTES).map((id) => Object.freeze({\n\t\t\t\tid,\n\t\t\t\tcolorScheme: THEME_COLOR_SCHEMES[id],\n\t\t\t\ttokens: Object.freeze({ ...THEME_PALETTES[id] })\n\t\t\t}));\n\t\t}\n\t\tconst BUILTIN_INSPECT_TOKENS = Object.freeze([\n\t\t\t{',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/index.js"],
            "find": '\t"light",\n\t"dark",\n\t"system"\n];\n/** Settings namespace owned by the theme plugin. */\nconst THEME_SETTINGS_NAMESPACE = "ui-theme";',
            "replace": '\t"light",\n\t"dark",\n\t"system",\n\t"catppuccin-mocha",\n\t"solarized-light",\n\t"ubuntu-dark"\n];\n/**\n * Base palette each built-in preference renders on; `system` follows the OS.\n * The Host boot script and the client registry both read the scheme from here,\n * never from the id.\n */\nconst THEME_COLOR_SCHEMES = {\n\tlight: "light",\n\tdark: "dark",\n\tsystem: "system",\n\t"catppuccin-mocha": "dark",\n\t"solarized-light": "light",\n\t"ubuntu-dark": "dark"\n};\n/**\n * Token tables of the color themes built in beside light/dark (the boot script\n * reads only each palette\'s `--dsw-alias-bg-base`; the browser registry applies\n * the whole table). See theme-settings.ts for the mapping notes and known\n * limitations.\n */\nconst THEME_PALETTES = Object.freeze({\n\t/** Catppuccin Mocha: base, mantle and crust surfaces; pastel accents. */\n\t"catppuccin-mocha": Object.freeze({\n\t\t"--dsw-alias-bg-base": "#1e1e2e",\n\t\t"--dsw-alias-bg-layer-1": "#282839",\n\t\t"--dsw-alias-bg-layer-2": "#313244",\n\t\t"--dsw-alias-bg-layer-3": "#3b3c4f",\n\t\t"--dsw-alias-bg-overlay": "#45475a",\n\t\t"--dsw-alias-bg-module-platform": "#313244",\n\t\t"--dsw-alias-bg-multi-select": "#181825",\n\t\t"--dsw-alias-bg-skeleton": "rgba(205, 214, 244, 0.08)",\n\t\t"--dsw-alias-border-inverted": "rgba(205, 214, 244, 0.06)",\n\t\t"--dsw-alias-border-inverted2": "rgba(205, 214, 244, 0.08)",\n\t\t"--dsw-alias-border-l1": "rgba(205, 214, 244, 0.06)",\n\t\t"--dsw-alias-border-l2-darkmode-thin": "rgba(205, 214, 244, 0.06)",\n\t\t"--dsw-alias-border-l2": "rgba(205, 214, 244, 0.12)",\n\t\t"--dsw-alias-border-l3": "rgba(205, 214, 244, 0.16)",\n\t\t"--dsw-alias-border-l4": "rgba(205, 214, 244, 0.20)",\n\t\t"--dsw-alias-brand-primary": "#89b4fa",\n\t\t"--dsw-alias-brand-primary-new-colorprimary-new-color": "#89b4fa",\n\t\t"--dsw-alias-brand-text": "#cdd6f4",\n\t\t"--dsw-alias-button-contrast-fill": "#cdd6f4",\n\t\t"--dsw-alias-button-elevated-fill": "#313244",\n\t\t"--dsw-alias-button-floating-fill": "#181825",\n\t\t"--dsw-alias-button-floating-hover": "#313244",\n\t\t"--dsw-alias-button-ghost-active-border": "#585b70",\n\t\t"--dsw-alias-button-ghost-active-fill": "#313244",\n\t\t"--dsw-alias-button-ghost-active-hover": "#45475a",\n\t\t"--dsw-alias-button-info-fill": "#74c7ec",\n\t\t"--dsw-alias-button-info-hover": "#89dceb",\n\t\t"--dsw-alias-button-primary-dimmed": "#45475a",\n\t\t"--dsw-alias-button-primary-hover": "#9bbffb",\n\t\t"--dsw-alias-interactive-bg-active": "rgba(205, 214, 244, 0.14)",\n\t\t"--dsw-alias-interactive-bg-hover-accent": "rgba(205, 214, 244, 0.24)",\n\t\t"--dsw-alias-interactive-bg-hover-danger": "rgba(243, 139, 168, 0.15)",\n\t\t"--dsw-alias-interactive-bg-hover-solid": "#313244",\n\t\t"--dsw-alias-interactive-bg-hover": "rgba(205, 214, 244, 0.08)",\n\t\t"--dsw-alias-label-caption": "#7f849c",\n\t\t"--dsw-alias-label-deep-diving": "#b4befe",\n\t\t"--dsw-alias-label-deep-diving-shimmer": "rgba(180, 190, 254, 0.35)",\n\t\t"--dsw-alias-label-dimmed": "#585b70",\n\t\t"--dsw-alias-label-primary-bluish": "#89b4fa",\n\t\t"--dsw-alias-label-primary-dimmed": "#bac2de",\n\t\t"--dsw-alias-label-primary-foreground": "#1e1e2e",\n\t\t"--dsw-alias-label-primary-inverted": "#1e1e2e",\n\t\t"--dsw-alias-label-primary": "#cdd6f4",\n\t\t"--dsw-alias-label-secondary": "#a6adc8",\n\t\t"--dsw-alias-label-shimmer": "rgba(205, 214, 244, 0.3)",\n\t\t"--dsw-alias-label-tertiary": "#7f849c",\n\t\t"--dsw-alias-link": "#89b4fa",\n\t\t"--dsw-alias-markdown-citation": "#313244",\n\t\t"--dsw-alias-markdown-code-block-banner": "#11111b",\n\t\t"--dsw-alias-markdown-code-block": "#181825",\n\t\t"--dsw-alias-markdown-code-segment-selected": "#313244",\n\t\t"--dsw-alias-markdown-code-segment-unselected": "#181825",\n\t\t"--dsw-alias-markdown-inline-code": "#313244",\n\t\t"--dsw-alias-markdown-placeholder": "#313244",\n\t\t"--dsw-alias-markdown-tag": "#313244",\n\t\t"--dsw-alias-scrollbar-bg-l1": "#313244",\n\t\t"--dsw-alias-scrollbar-bg-l2": "#45475a",\n\t\t"--dsw-alias-scrollbar-hover-l1": "#45475a",\n\t\t"--dsw-alias-scrollbar-hover-l2": "#585b70",\n\t\t"--dsw-alias-state-business-primary": "#89b4fa",\n\t\t"--dsw-alias-state-business-tertiary": "rgba(137, 180, 250, 0.16)",\n\t\t"--dsw-alias-code-diff-added": "rgba(166, 227, 161, 0.12)",\n\t\t"--dsw-alias-code-diff-deleted": "rgba(243, 139, 168, 0.12)",\n\t\t"--dsw-alias-file-diff-added-bg": "rgb(38 48 44)",\n\t\t"--dsw-alias-file-diff-added-gutter": "rgb(30 38 36)",\n\t\t"--dsw-alias-file-diff-added-marker": "#a6e3a1",\n\t\t"--dsw-alias-file-diff-deleted-bg": "rgb(54 38 48)",\n\t\t"--dsw-alias-file-diff-deleted-gutter": "rgb(44 30 40)",\n\t\t"--dsw-alias-file-diff-deleted-marker": "#f38ba8",\n\t\t"--dsw-alias-state-done-primary": "#cba6f7",\n\t\t"--dsw-alias-state-error-primary": "#f38ba8",\n\t\t"--dsw-alias-state-error-secondary": "#f38ba8",\n\t\t"--dsw-alias-state-idle-primary": "#6c7086",\n\t\t"--dsw-alias-state-success-primary": "#a6e3a1",\n\t\t"--dsw-alias-state-success-secondary": "#a6e3a1",\n\t\t"--dsw-alias-state-success-tertiary": "rgba(166, 227, 161, 0.15)",\n\t\t"--dsw-alias-state-warn-label": "#f9e2af",\n\t\t"--dsw-alias-state-warn-primary": "#f9e2af",\n\t\t"--dsw-alias-state-warn-secondary": "#f9e2af",\n\t\t"--dsw-alias-state-warn-tertiary": "rgba(249, 226, 175, 0.15)",\n\t\t"--dsw-alias-switch-thumb": "#a6adc8",\n\t\t"--dsw-alias-toast-bg": "#45475a",\n\t\t"--dsw-alias-toast-label": "#cdd6f4",\n\t\t"--dsw-alias-tooltip-bg": "#45475a",\n\t\t"--dsw-menu-surface-fill": "rgba(49, 50, 68, 0.72)",\n\t\t"--dsw-alias-menu-group-header-fill": "rgba(49, 50, 68, 0.94)",\n\t\t"--dsw-specific-bubble-highlight": "#45475a",\n\t\t"--dsw-specific-bubble": "#313244",\n\t\t"--dsw-specific-input-major": "#181825",\n\t\t"--dsw-specific-login-input": "#11111b",\n\t\t"--dsw-specific-selector": "#313244",\n\t\t"--dsw-specific-sidebar-fill": "#181825",\n\t\t"--dsw-specific-sidebar-nav-item-active-accent": "#313244",\n\t\t"--dsw-specific-sidebar-nav-item-active": "#313244",\n\t\t"--dsw-specific-tip": "#313244",\n\t\t"--dsw-specific-menu": "rgba(49, 50, 68, 0.94)",\n\t\t"--dsw-alias-label-document-preview": "#a6adc8",\n\t\t"--shiki-token-constant": "#fab387",\n\t\t"--shiki-token-string": "#a6e3a1",\n\t\t"--shiki-token-comment": "#6c7086",\n\t\t"--shiki-token-keyword": "#cba6f7",\n\t\t"--shiki-token-parameter": "#eba0ac",\n\t\t"--shiki-token-function": "#89b4fa",\n\t\t"--shiki-token-string-expression": "#94e2d5",\n\t\t"--shiki-token-punctuation": "#9399b2",\n\t\t"--shiki-token-link": "#89b4fa",\n\t}),\n\t/** Solarized Light: base3 canvas and base2 panels; accent and markers deepened one step for AA. */\n\t"solarized-light": Object.freeze({\n\t\t"--dsw-alias-bg-base": "#fdf6e3",\n\t\t"--dsw-alias-bg-layer-1": "#fdf6e3",\n\t\t"--dsw-alias-bg-layer-2": "#fdf6e3",\n\t\t"--dsw-alias-bg-layer-3": "#fdf6e3",\n\t\t"--dsw-alias-bg-overlay": "#eee8d5",\n\t\t"--dsw-alias-bg-module-platform": "#eee8d5",\n\t\t"--dsw-alias-bg-multi-select": "#eee8d5",\n\t\t"--dsw-alias-bg-skeleton": "rgba(7, 54, 66, 0.05)",\n\t\t"--dsw-alias-border-l1": "rgba(7, 54, 66, 0.06)",\n\t\t"--dsw-alias-border-l2-darkmode-thin": "rgba(7, 54, 66, 0.10)",\n\t\t"--dsw-alias-border-l2": "rgba(7, 54, 66, 0.14)",\n\t\t"--dsw-alias-border-l3": "rgba(7, 54, 66, 0.18)",\n\t\t"--dsw-alias-border-l4": "rgba(7, 54, 66, 0.22)",\n\t\t"--dsw-alias-brand-primary": "#1e6fa8",\n\t\t"--dsw-alias-brand-primary-new-colorprimary-new-color": "#1e6fa8",\n\t\t"--dsw-alias-brand-text": "#073642",\n\t\t"--dsw-alias-button-contrast-fill": "#586e75",\n\t\t"--dsw-alias-button-elevated-fill": "#fdf6e3",\n\t\t"--dsw-alias-button-floating-fill": "#fdf6e3",\n\t\t"--dsw-alias-button-floating-hover": "#eee8d5",\n\t\t"--dsw-alias-button-ghost-active-border": "#93a1a1",\n\t\t"--dsw-alias-button-ghost-active-fill": "#e3ddc8",\n\t\t"--dsw-alias-button-ghost-active-hover": "#ddd6c1",\n\t\t"--dsw-alias-button-info-fill": "#1e6fa8",\n\t\t"--dsw-alias-button-info-hover": "#4085b5",\n\t\t"--dsw-alias-button-primary-dimmed": "#e3ddc8",\n\t\t"--dsw-alias-button-primary-hover": "#4085b5",\n\t\t"--dsw-alias-interactive-bg-active": "rgba(7, 54, 66, 0.10)",\n\t\t"--dsw-alias-interactive-bg-hover-accent": "rgba(30, 111, 168, 0.14)",\n\t\t"--dsw-alias-interactive-bg-hover-danger": "rgba(220, 50, 47, 0.08)",\n\t\t"--dsw-alias-interactive-bg-hover-solid": "#eee8d5",\n\t\t"--dsw-alias-interactive-bg-hover": "rgba(7, 54, 66, 0.06)",\n\t\t"--dsw-alias-label-caption": "#657b83",\n\t\t"--dsw-alias-label-deep-diving": "#1e6fa8",\n\t\t"--dsw-alias-label-deep-diving-shimmer": "rgba(30, 111, 168, 0.3)",\n\t\t"--dsw-alias-label-dimmed": "#93a1a1",\n\t\t"--dsw-alias-label-primary-bluish": "#1e6fa8",\n\t\t"--dsw-alias-label-primary-dimmed": "#073642",\n\t\t"--dsw-alias-label-primary-foreground": "#fdf6e3",\n\t\t"--dsw-alias-label-primary-inverted": "#fdf6e3",\n\t\t"--dsw-alias-label-primary": "#073642",\n\t\t"--dsw-alias-label-secondary": "#586e75",\n\t\t"--dsw-alias-label-shimmer": "rgba(7, 54, 66, 0.3)",\n\t\t"--dsw-alias-label-tertiary": "#657b83",\n\t\t"--dsw-alias-link": "#1e6fa8",\n\t\t"--dsw-alias-markdown-citation": "#e3ddc8",\n\t\t"--dsw-alias-markdown-code-block-banner": "#e8e2cf",\n\t\t"--dsw-alias-markdown-code-block": "#eee8d5",\n\t\t"--dsw-alias-markdown-code-segment-selected": "#fdf6e3",\n\t\t"--dsw-alias-markdown-code-segment-unselected": "#e8e2cf",\n\t\t"--dsw-alias-markdown-inline-code": "#eee8d5",\n\t\t"--dsw-alias-markdown-placeholder": "#eee8d5",\n\t\t"--dsw-alias-markdown-tag": "#e8e2cf",\n\t\t"--dsw-alias-scrollbar-bg-l1": "#ddd6c1",\n\t\t"--dsw-alias-scrollbar-bg-l2": "#ddd6c1",\n\t\t"--dsw-alias-scrollbar-hover-l1": "#c9c1a8",\n\t\t"--dsw-alias-scrollbar-hover-l2": "#c9c1a8",\n\t\t"--dsw-alias-state-business-primary": "#1e6fa8",\n\t\t"--dsw-alias-state-business-tertiary": "#dbe7ec",\n\t\t"--dsw-alias-code-diff-added": "rgba(133, 153, 0, 0.16)",\n\t\t"--dsw-alias-code-diff-deleted": "rgba(220, 50, 47, 0.12)",\n\t\t"--dsw-alias-file-diff-added-bg": "rgb(231 229 186)",\n\t\t"--dsw-alias-file-diff-added-gutter": "rgb(241 237 205)",\n\t\t"--dsw-alias-file-diff-added-marker": "#667600",\n\t\t"--dsw-alias-file-diff-deleted-bg": "rgb(249 222 205)",\n\t\t"--dsw-alias-file-diff-deleted-gutter": "rgb(251 234 218)",\n\t\t"--dsw-alias-file-diff-deleted-marker": "#c9302c",\n\t\t"--dsw-alias-state-done-primary": "#6c71c4",\n\t\t"--dsw-alias-state-error-primary": "#c9302c",\n\t\t"--dsw-alias-state-error-secondary": "#c9302c",\n\t\t"--dsw-alias-state-idle-primary": "#93a1a1",\n\t\t"--dsw-alias-state-success-primary": "#667600",\n\t\t"--dsw-alias-state-success-secondary": "#667600",\n\t\t"--dsw-alias-state-success-tertiary": "#e3e7cc",\n\t\t"--dsw-alias-state-warn-label": "#8a6800",\n\t\t"--dsw-alias-state-warn-primary": "#a07800",\n\t\t"--dsw-alias-state-warn-secondary": "#a07800",\n\t\t"--dsw-alias-state-warn-tertiary": "#efe6c4",\n\t\t"--dsw-alias-switch-thumb": "#fdf6e3",\n\t\t"--dsw-alias-toast-bg": "#073642",\n\t\t"--dsw-alias-toast-label": "#fdf6e3",\n\t\t"--dsw-alias-tooltip-bg": "#073642",\n\t\t"--dsw-menu-surface-fill": "rgba(253, 246, 227, 0.86)",\n\t\t"--dsw-alias-menu-group-header-fill": "rgba(238, 232, 213, 0.94)",\n\t\t"--dsw-specific-bubble-highlight": "#e3ddc8",\n\t\t"--dsw-specific-bubble": "#eee8d5",\n\t\t"--dsw-specific-input-major": "#fdf6e3",\n\t\t"--dsw-specific-login-input": "#eee8d5",\n\t\t"--dsw-specific-selector": "#eee8d5",\n\t\t"--dsw-specific-sidebar-fill": "#eee8d5",\n\t\t"--dsw-specific-sidebar-nav-item-active-accent": "#d8e6e3",\n\t\t"--dsw-specific-sidebar-nav-item-active": "#e3ddc8",\n\t\t"--dsw-specific-tip": "#eee8d5",\n\t\t"--dsw-specific-menu": "rgba(238, 232, 213, 0.94)",\n\t\t"--dsw-alias-label-document-preview": "#586e75",\n\t\t"--shiki-token-constant": "#d33682",\n\t\t"--shiki-token-string": "#2aa198",\n\t\t"--shiki-token-comment": "#93a1a1",\n\t\t"--shiki-token-keyword": "#859900",\n\t\t"--shiki-token-parameter": "#cb4b16",\n\t\t"--shiki-token-function": "#268bd2",\n\t\t"--shiki-token-string-expression": "#2aa198",\n\t\t"--shiki-token-punctuation": "#586e75",\n\t\t"--shiki-token-link": "#1e6fa8",\n\t}),\n\t/** Ubuntu Dark: the Yaru aubergine surface line under Ubuntu orange; accent text lightened for AA. */\n\t"ubuntu-dark": Object.freeze({\n\t\t"--dsw-alias-bg-base": "#421134",\n\t\t"--dsw-alias-bg-layer-1": "#4e1a40",\n\t\t"--dsw-alias-bg-layer-2": "#572149",\n\t\t"--dsw-alias-bg-layer-3": "#5e2750",\n\t\t"--dsw-alias-bg-overlay": "#77216f",\n\t\t"--dsw-alias-bg-module-platform": "#572149",\n\t\t"--dsw-alias-bg-multi-select": "#38092a",\n\t\t"--dsw-alias-bg-skeleton": "rgba(247, 247, 247, 0.08)",\n\t\t"--dsw-alias-border-inverted": "rgba(247, 247, 247, 0.06)",\n\t\t"--dsw-alias-border-inverted2": "rgba(247, 247, 247, 0.08)",\n\t\t"--dsw-alias-border-l1": "rgba(247, 247, 247, 0.06)",\n\t\t"--dsw-alias-border-l2-darkmode-thin": "rgba(247, 247, 247, 0.06)",\n\t\t"--dsw-alias-border-l2": "rgba(247, 247, 247, 0.12)",\n\t\t"--dsw-alias-border-l3": "rgba(247, 247, 247, 0.16)",\n\t\t"--dsw-alias-border-l4": "rgba(247, 247, 247, 0.20)",\n\t\t"--dsw-alias-brand-primary": "#e95420",\n\t\t"--dsw-alias-brand-primary-new-colorprimary-new-color": "#e95420",\n\t\t"--dsw-alias-brand-text": "#f7f7f7",\n\t\t"--dsw-alias-button-contrast-fill": "#f7f7f7",\n\t\t"--dsw-alias-button-elevated-fill": "#572149",\n\t\t"--dsw-alias-button-floating-fill": "#38092a",\n\t\t"--dsw-alias-button-floating-hover": "#572149",\n\t\t"--dsw-alias-button-ghost-active-border": "#873b80",\n\t\t"--dsw-alias-button-ghost-active-fill": "#572149",\n\t\t"--dsw-alias-button-ghost-active-hover": "#77216f",\n\t\t"--dsw-alias-button-info-fill": "#007aa6",\n\t\t"--dsw-alias-button-info-hover": "#0098cf",\n\t\t"--dsw-alias-button-primary-dimmed": "#77216f",\n\t\t"--dsw-alias-button-primary-hover": "#f08966",\n\t\t"--dsw-alias-interactive-bg-active": "rgba(247, 247, 247, 0.14)",\n\t\t"--dsw-alias-interactive-bg-hover-accent": "rgba(247, 247, 247, 0.24)",\n\t\t"--dsw-alias-interactive-bg-hover-danger": "rgba(239, 110, 125, 0.15)",\n\t\t"--dsw-alias-interactive-bg-hover-solid": "#572149",\n\t\t"--dsw-alias-interactive-bg-hover": "rgba(247, 247, 247, 0.08)",\n\t\t"--dsw-alias-label-caption": "#b181ac",\n\t\t"--dsw-alias-label-deep-diving": "#c6a7c4",\n\t\t"--dsw-alias-label-deep-diving-shimmer": "rgba(198, 167, 196, 0.35)",\n\t\t"--dsw-alias-label-dimmed": "#873b80",\n\t\t"--dsw-alias-label-primary-bluish": "#ee7f58",\n\t\t"--dsw-alias-label-primary-dimmed": "#d4bdd2",\n\t\t"--dsw-alias-label-primary-foreground": "#2c001e",\n\t\t"--dsw-alias-label-primary-inverted": "#2c001e",\n\t\t"--dsw-alias-label-primary": "#f7f7f7",\n\t\t"--dsw-alias-label-secondary": "#c7a7c4",\n\t\t"--dsw-alias-label-shimmer": "rgba(247, 247, 247, 0.3)",\n\t\t"--dsw-alias-label-tertiary": "#b181ac",\n\t\t"--dsw-alias-link": "#ee7f58",\n\t\t"--dsw-alias-markdown-citation": "#572149",\n\t\t"--dsw-alias-markdown-code-block-banner": "#2c001e",\n\t\t"--dsw-alias-markdown-code-block": "#38092a",\n\t\t"--dsw-alias-markdown-code-segment-selected": "#572149",\n\t\t"--dsw-alias-markdown-code-segment-unselected": "#38092a",\n\t\t"--dsw-alias-markdown-inline-code": "#572149",\n\t\t"--dsw-alias-markdown-placeholder": "#572149",\n\t\t"--dsw-alias-markdown-tag": "#572149",\n\t\t"--dsw-alias-scrollbar-bg-l1": "#572149",\n\t\t"--dsw-alias-scrollbar-bg-l2": "#77216f",\n\t\t"--dsw-alias-scrollbar-hover-l1": "#77216f",\n\t\t"--dsw-alias-scrollbar-hover-l2": "#873b80",\n\t\t"--dsw-alias-state-business-primary": "#ee7f58",\n\t\t"--dsw-alias-state-business-tertiary": "rgba(238, 127, 88, 0.16)",\n\t\t"--dsw-alias-code-diff-added": "rgba(20, 187, 45, 0.12)",\n\t\t"--dsw-alias-code-diff-deleted": "rgba(239, 110, 125, 0.12)",\n\t\t"--dsw-alias-file-diff-added-bg": "rgb(52 68 50)",\n\t\t"--dsw-alias-file-diff-added-gutter": "rgb(41 53 39)",\n\t\t"--dsw-alias-file-diff-added-marker": "#14bb2d",\n\t\t"--dsw-alias-file-diff-deleted-bg": "rgb(118 45 74)",\n\t\t"--dsw-alias-file-diff-deleted-gutter": "rgb(92 35 58)",\n\t\t"--dsw-alias-file-diff-deleted-marker": "#ef6e7d",\n\t\t"--dsw-alias-state-done-primary": "#ac7daa",\n\t\t"--dsw-alias-state-error-primary": "#ef6e7d",\n\t\t"--dsw-alias-state-error-secondary": "#ef6e7d",\n\t\t"--dsw-alias-state-idle-primary": "#836b80",\n\t\t"--dsw-alias-state-success-primary": "#14bb2d",\n\t\t"--dsw-alias-state-success-secondary": "#14bb2d",\n\t\t"--dsw-alias-state-success-tertiary": "rgba(20, 187, 45, 0.15)",\n\t\t"--dsw-alias-state-warn-label": "#f99b11",\n\t\t"--dsw-alias-state-warn-primary": "#f99b11",\n\t\t"--dsw-alias-state-warn-secondary": "#f99b11",\n\t\t"--dsw-alias-state-warn-tertiary": "rgba(249, 155, 17, 0.15)",\n\t\t"--dsw-alias-switch-thumb": "#c7a7c4",\n\t\t"--dsw-alias-toast-bg": "#77216f",\n\t\t"--dsw-alias-toast-label": "#f7f7f7",\n\t\t"--dsw-alias-tooltip-bg": "#77216f",\n\t\t"--dsw-menu-surface-fill": "rgba(87, 33, 73, 0.72)",\n\t\t"--dsw-alias-menu-group-header-fill": "rgba(87, 33, 73, 0.94)",\n\t\t"--dsw-specific-bubble-highlight": "#77216f",\n\t\t"--dsw-specific-bubble": "#572149",\n\t\t"--dsw-specific-input-major": "#38092a",\n\t\t"--dsw-specific-login-input": "#2c001e",\n\t\t"--dsw-specific-selector": "#572149",\n\t\t"--dsw-specific-sidebar-fill": "#38092a",\n\t\t"--dsw-specific-sidebar-nav-item-active-accent": "#572149",\n\t\t"--dsw-specific-sidebar-nav-item-active": "#572149",\n\t\t"--dsw-specific-tip": "#572149",\n\t\t"--dsw-specific-menu": "rgba(87, 33, 73, 0.94)",\n\t\t"--dsw-alias-label-document-preview": "#c7a7c4",\n\t\t"--shiki-token-constant": "#f99b11",\n\t\t"--shiki-token-string": "#14bb2d",\n\t\t"--shiki-token-comment": "#878787",\n\t\t"--shiki-token-keyword": "#ee7f58",\n\t\t"--shiki-token-parameter": "#b992b7",\n\t\t"--shiki-token-function": "#19b6ee",\n\t\t"--shiki-token-string-expression": "#48c5f2",\n\t\t"--shiki-token-punctuation": "#aea79f",\n\t\t"--shiki-token-link": "#ee7f58",\n\t})\n});\n/** Settings namespace owned by the theme plugin. */\nconst THEME_SETTINGS_NAMESPACE = "ui-theme";',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/index.js"],
            "find": 'const LIGHT_BACKGROUND = "#fff";\nconst DARK_BACKGROUND = "#151517";\n/** CSS that colors the document canvas before any script executes. */\nfunction bootThemeStyle(preference) {\n\tconst light = `:root{color-scheme:light}body{background-color:${LIGHT_BACKGROUND};--dsh-boot-bg:${LIGHT_BACKGROUND}}`;\n\tconst dark = `:root{color-scheme:dark}body{background-color:${DARK_BACKGROUND};--dsh-boot-bg:${DARK_BACKGROUND}}`;\n\tif (preference === "light") return light;\n\tif (preference === "dark") return dark;\n\treturn `${light}@media(prefers-color-scheme:dark){${dark}}`;\n}\n/** Build the body script that installs the palette selector and font variables. */',
            "replace": 'const LIGHT_BACKGROUND = "#fff";\nconst DARK_BACKGROUND = "#151517";\n/** The palette\'s own canvas for a color theme; the base pair and `system` return undefined. */\nfunction paletteBackground(preference) {\n\treturn preference === "light" || preference === "dark" || preference === "system" ? void 0 : THEME_PALETTES[preference]["--dsw-alias-bg-base"];\n}\n/** CSS that colors the document canvas before any script executes. */\nfunction bootThemeStyle(preference) {\n\tconst canvas = (scheme) => {\n\t\tconst background = paletteBackground(preference) ?? (scheme === "dark" ? DARK_BACKGROUND : LIGHT_BACKGROUND);\n\t\treturn `:root{color-scheme:${scheme}}body{background-color:${background};--dsh-boot-bg:${background}}`;\n\t};\n\tconst scheme = THEME_COLOR_SCHEMES[preference];\n\tif (scheme === "system")\n\t\treturn `${canvas("light")}@media(prefers-color-scheme:dark){${canvas("dark")}`;\n\treturn canvas(scheme);\n}\n/** Build the body script that installs the palette selector and font variables. */',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/index.js"],
            "find": '\t}).join("");\n\treturn `(() => {\n  const preference = ${JSON.stringify(preference)}\n  const systemDark = preference === \'system\'\n    && typeof matchMedia !== \'undefined\'\n    && matchMedia(\'(prefers-color-scheme: dark)\').matches\n  const dark = preference === \'dark\' || systemDark\n  document.documentElement.dataset.dsThemeSource = preference\n  document.body.toggleAttribute(\'data-ds-dark-theme\', dark)${sizes}${families}\n})()`;',
            "replace": '\t}).join("");\n\treturn `(() => {\n  const scheme = ${JSON.stringify(THEME_COLOR_SCHEMES[preference])}\n  const systemDark = scheme === \'system\'\n    && typeof matchMedia !== \'undefined\'\n    && matchMedia(\'(prefers-color-scheme: dark)\').matches\n  const dark = scheme === \'dark\' || systemDark\n  document.documentElement.dataset.dsThemeSource = scheme\n  document.body.toggleAttribute(\'data-ds-dark-theme\', dark)${sizes}${families}\n})()`;',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/types/theme-settings.d.ts"],
            "find": 'import z from \'@deepseek-ai/schemastery\';\n/** Built-in preferences accepted at the registry and settings boundaries. */\nexport declare const THEME_PREFERENCES: readonly ["light", "dark", "system"];\n/** Settings namespace owned by the theme plugin. */\nexport declare const THEME_SETTINGS_NAMESPACE = "ui-theme";',
            "replace": 'import z from \'@deepseek-ai/dsh-schemastery\';\n/** Built-in preferences accepted at the registry and settings boundaries. */\nexport declare const THEME_PREFERENCES: readonly ["light", "dark", "system", "catppuccin-mocha", "solarized-light", "ubuntu-dark"];\n/** Settings namespace owned by the theme plugin. */\nexport declare const THEME_SETTINGS_NAMESPACE = "ui-theme";',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/types/theme-settings.d.ts"],
            "find": '/** Theme preference persisted by the product Appearance row. */\nexport type ThemePreference = typeof THEME_PREFERENCES[number];\n/** Default preference when the user-settings document has no override. */\nexport declare const DEFAULT_PREFERENCE: ThemePreference;',
            "replace": '/** Theme preference persisted by the product Appearance row. */\nexport type ThemePreference = typeof THEME_PREFERENCES[number];\n/** Base palette each built-in preference renders on; `system` follows the OS. */\nexport type ThemeColorScheme = \'light\' | \'dark\' | \'system\';\n/** Base palette per built-in preference. */\nexport declare const THEME_COLOR_SCHEMES: {\n    readonly light: "light";\n    readonly dark: "dark";\n    readonly system: "system";\n    readonly "catppuccin-mocha": "dark";\n    readonly "solarized-light": "light";\n    readonly "ubuntu-dark": "dark";\n};\n/** Alias-layer token overrides applied as inline variables over the base palette (`--dsw-alias-*`, `--dsw-specific-*`, menu fills, `--shiki-token-*`). */\nexport type ThemePalette = Readonly<Record<string, string>>;\nexport declare const THEME_PALETTES: Readonly<Record<"catppuccin-mocha" | "solarized-light" | "ubuntu-dark", ThemePalette>>;\n/** Default preference when the user-settings document has no override. */\nexport declare const DEFAULT_PREFERENCE: ThemePreference;',
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/types/client/locales.d.ts"],
            "find": "export declare const zh: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
            "replace": "export declare const zh: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'appearance.catppuccin-mocha': string;\n    'appearance.solarized-light': string;\n    'appearance.ubuntu-dark': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/types/client/locales.d.ts"],
            "find": "export declare const en: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
            "replace": "export declare const en: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'appearance.catppuccin-mocha': string;\n    'appearance.solarized-light': string;\n    'appearance.ubuntu-dark': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/types/client/locales.d.ts"],
            "find": "export declare const ja: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
            "replace": "export declare const ja: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'appearance.catppuccin-mocha': string;\n    'appearance.solarized-light': string;\n    'appearance.ubuntu-dark': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/types/client/locales.d.ts"],
            "find": "export declare const es: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
            "replace": "export declare const es: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'appearance.catppuccin-mocha': string;\n    'appearance.solarized-light': string;\n    'appearance.ubuntu-dark': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/types/client/locales.d.ts"],
            "find": "export declare const fr: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
            "replace": "export declare const fr: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'appearance.catppuccin-mocha': string;\n    'appearance.solarized-light': string;\n    'appearance.ubuntu-dark': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/types/client/locales.d.ts"],
            "find": "export declare const de: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
            "replace": "export declare const de: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'appearance.catppuccin-mocha': string;\n    'appearance.solarized-light': string;\n    'appearance.ubuntu-dark': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/types/client/locales.d.ts"],
            "find": "export declare const ru: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
            "replace": "export declare const ru: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'appearance.catppuccin-mocha': string;\n    'appearance.solarized-light': string;\n    'appearance.ubuntu-dark': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-theme",
            "files": ["lib/types/client/locales.d.ts"],
            "find": "export declare const pt: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
            "replace": "export declare const pt: {\n    'appearance.title': string;\n    'appearance.light': string;\n    'appearance.dark': string;\n    'appearance.system': string;\n    'appearance.catppuccin-mocha': string;\n    'appearance.solarized-light': string;\n    'appearance.ubuntu-dark': string;\n    'fontSize.text.title': string;\n    'fontSize.text.description': string;\n    'fontSize.text.increase': string;\n    'fontSize.text.decrease': string;\n    'fontSize.code.title': string;",
        },
    ]
)

# The composer's activity pill (client-ui-chat StatsPills) reads the desktop
# bridge's `agentActivity` projection — the live agent concurrency (the main
# agent while its turn is open plus the running sub-agents) — as a reading
# beside the turn/step counts, in Detailed and Compact alike. The pill code
# and the reading's copy in every dictionary; the src and the built bundle
# carry the same change.
VENDOR_PATCHES.extend(
    [
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/chat/StatsPills.tsx"],
            "find": "// Type-only: merges the sessionStats key into SessionProjectionMap for useProjection.\nimport type {} from '@deepseek-ai/dsh-session-stats/client'",
            "replace": "// Type-only: merges the sessionStats key into SessionProjectionMap for useProjection.\nimport type {} from '@deepseek-ai/dsh-session-stats/client'\n// Type-only: the module SessionProjectionMap lives in.\nimport type {} from '@deepseek-ai/dsh-session-projection/types'",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/chat/StatsPills.tsx"],
            "find": "import css from './StatsPills.module.css'\nimport dialogCss from './stat-dialog.module.css'\n",
            "replace": "import css from './StatsPills.module.css'\nimport dialogCss from './stat-dialog.module.css'\n\ndeclare module '@deepseek-ai/dsh-session-projection/types' {\n  interface SessionProjectionMap {\n    /**\n     * The desktop bridge's live agent concurrency (CodeSmith-only, not an\n     * upstream unit): `running` counts the main agent while its turn is open\n     * plus the running sub-agents, `subagents` the sub-agent share alone.\n     */\n    agentActivity: { readonly running: number; readonly subagents: number }\n  }\n}\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/chat/StatsPills.tsx"],
            "find": "/** One or two reading segments, visually joined by a separator glyph. */\nfunction reading(first: string, second: string | null): Pick<PillContent, 'label' | 'text'> {\n  if (second === null) return { label: first, text: first }\n  return {\n    label: (\n      <>\n        {first}\n        <span className={css.sep} aria-hidden>·</span>\n        {second}\n      </>\n    ),\n    text: `${first} · ${second}`,\n  }\n}",
            "replace": "/**\n * The shown reading segments, visually joined by a separator glyph. A null\n * segment is absent; with every segment null the reading has no text and the\n * caller renders nothing.\n */\nfunction reading(...parts: (string | null)[]): Pick<PillContent, 'label' | 'text'> {\n  const shown = parts.filter((part): part is string => part !== null)\n  const [first = '', ...rest] = shown\n  let label: ReactNode = first\n  for (const part of rest) {\n    label = (\n      <>\n        {label}\n        <span className={css.sep} aria-hidden>·</span>\n        {part}\n      </>\n    )\n  }\n  return { label, text: shown.join(' · ') }\n}",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/chat/StatsPills.tsx"],
            "find": "/**\n * Turn and step counts with whole-session speed, opening the time and speed\n * dialog; Compact keeps only the speed reading.\n */\nexport const ActivityPill = memo(function ActivityPill({ useChat, useProjection, usePerformanceUsage, t }: StatPillProps) {\n  const mode = usePerformanceUsage(value => value)\n  const stats = useSessionStats(useChat, useProjection)\n  const speed = stats.decodeMs > 0 ? decodeSpeed(stats, t) : null\n  const icon = <IconGaugeOutlineRegular />\n  if (mode === 'compact') return speed === null ? null : <PlainPill stat=\"activity\" icon={icon} {...reading(speed, null)} />\n  if (stats.steps === 0) return null\n  const counts = t('stats.counts', { turns: stats.turns, steps: stats.steps })\n  const content: PillContent = { stat: 'activity', icon, ...reading(counts, speed) }",
            "replace": "/**\n * Live agent concurrency (the bridge's `agentActivity`: the main agent while\n * its turn is open plus the running sub-agents; absent at rest), turn and\n * step counts and whole-session speed, opening the time and speed dialog.\n * Compact keeps the live readings (agents, speed).\n */\nexport const ActivityPill = memo(function ActivityPill({ useChat, useProjection, usePerformanceUsage, t }: StatPillProps) {\n  const mode = usePerformanceUsage(value => value)\n  const stats = useSessionStats(useChat, useProjection)\n  const speed = stats.decodeMs > 0 ? decodeSpeed(stats, t) : null\n  const agents = useProjection('agentActivity')?.running ?? 0\n  const agentsText = agents > 0\n    ? t(agents === 1 ? 'stats.agentsRunning.one' : 'stats.agentsRunning.other', { count: agents })\n    : null\n  const icon = <IconGaugeOutlineRegular />\n  if (mode === 'compact') {\n    const live = reading(agentsText, speed)\n    return live.text === '' ? null : <PlainPill stat=\"activity\" icon={icon} {...live} />\n  }\n  // Before the first step settles only the live count reads: the counts would say 0 turns 0 steps.\n  if (stats.steps === 0) {\n    return agentsText === null ? null : <PlainPill stat=\"activity\" icon={icon} {...reading(agentsText)} />\n  }\n  const counts = t('stats.counts', { turns: stats.turns, steps: stats.steps })\n  const content: PillContent = { stat: 'activity', icon, ...reading(agentsText, counts, speed) }",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t/** One or two reading segments, visually joined by a separator glyph. */\n\t\tfunction reading(first, second) {\n\t\t\tif (second === null) return {\n\t\t\t\tlabel: first,\n\t\t\t\ttext: first\n\t\t\t};\n\t\t\treturn {\n\t\t\t\tlabel: (0, react_jsx_runtime.jsxs)(react_jsx_runtime.Fragment, { children: [\n\t\t\t\t\tfirst,\n\t\t\t\t\t(0, react_jsx_runtime.jsx)(\"span\", {\n\t\t\t\t\t\tclassName: StatsPills_module_css_default.sep,\n\t\t\t\t\t\t\"aria-hidden\": true,\n\t\t\t\t\t\tchildren: \"·\"\n\t\t\t\t\t}),\n\t\t\t\t\tsecond\n\t\t\t\t] }),\n\t\t\t\ttext: `${first} · ${second}`\n\t\t\t};\n\t\t}",
            "replace": "\t\t/**\n\t\t* The shown reading segments, visually joined by a separator glyph. A null\n\t\t* segment is absent; with every segment null the reading has no text and the\n\t\t* caller renders nothing.\n\t\t*/\n\t\tfunction reading(...parts) {\n\t\t\tconst shown = parts.filter((part) => part !== null);\n\t\t\tconst [first = \"\", ...rest] = shown;\n\t\t\tlet label = first;\n\t\t\tfor (const part of rest) {\n\t\t\t\tlabel = (0, react_jsx_runtime.jsxs)(react_jsx_runtime.Fragment, { children: [\n\t\t\t\t\tlabel,\n\t\t\t\t\t(0, react_jsx_runtime.jsx)(\"span\", {\n\t\t\t\t\t\tclassName: StatsPills_module_css_default.sep,\n\t\t\t\t\t\t\"aria-hidden\": true,\n\t\t\t\t\t\tchildren: \"·\"\n\t\t\t\t\t}),\n\t\t\t\t\tpart\n\t\t\t\t] });\n\t\t\t}\n\t\t\treturn { label, text: shown.join(\" · \") };\n\t\t}",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t/**\n\t\t* Turn and step counts with whole-session speed, opening the time and speed\n\t\t* dialog; Compact keeps only the speed reading.\n\t\t*/\n\t\tconst ActivityPill = (0, react.memo)(function ActivityPill({ useChat, useProjection, usePerformanceUsage, t }) {\n\t\t\tconst mode = usePerformanceUsage((value) => value);\n\t\t\tconst stats = useSessionStats(useChat, useProjection);\n\t\t\tconst speed = stats.decodeMs > 0 ? decodeSpeed(stats, t) : null;\n\t\t\tconst icon = (0, react_jsx_runtime.jsx)(_deepseek_ai_dsh_client_ui_primitives.IconGaugeOutlineRegular, {});\n\t\t\tif (mode === \"compact\") return speed === null ? null : (0, react_jsx_runtime.jsx)(PlainPill, {\n\t\t\t\tstat: \"activity\",\n\t\t\t\ticon,\n\t\t\t\t...reading(speed, null)\n\t\t\t});\n\t\t\tif (stats.steps === 0) return null;\n\t\t\tconst counts = t(\"stats.counts\", {\n\t\t\t\tturns: stats.turns,\n\t\t\t\tsteps: stats.steps\n\t\t\t});\n\t\t\tconst content = {\n\t\t\t\tstat: \"activity\",\n\t\t\t\ticon,\n\t\t\t\t...reading(counts, speed)\n\t\t\t};",
            "replace": "\t\t/**\n\t\t* Live agent concurrency (the bridge's `agentActivity`: the main agent while\n\t\t* its turn is open plus the running sub-agents; absent at rest), turn and\n\t\t* step counts and whole-session speed, opening the time and speed dialog.\n\t\t* Compact keeps the live readings (agents, speed).\n\t\t*/\n\t\tconst ActivityPill = (0, react.memo)(function ActivityPill({ useChat, useProjection, usePerformanceUsage, t }) {\n\t\t\tconst mode = usePerformanceUsage((value) => value);\n\t\t\tconst stats = useSessionStats(useChat, useProjection);\n\t\t\tconst speed = stats.decodeMs > 0 ? decodeSpeed(stats, t) : null;\n\t\t\tconst agents = useProjection(\"agentActivity\")?.running ?? 0;\n\t\t\tconst agentsText = agents > 0 ? t(agents === 1 ? \"stats.agentsRunning.one\" : \"stats.agentsRunning.other\", { count: agents }) : null;\n\t\t\tconst icon = (0, react_jsx_runtime.jsx)(_deepseek_ai_dsh_client_ui_primitives.IconGaugeOutlineRegular, {});\n\t\t\tif (mode === \"compact\") {\n\t\t\t\tconst live = reading(agentsText, speed);\n\t\t\t\treturn live.text === \"\" ? null : (0, react_jsx_runtime.jsx)(PlainPill, {\n\t\t\t\t\tstat: \"activity\",\n\t\t\t\t\ticon,\n\t\t\t\t\t...live\n\t\t\t\t});\n\t\t\t}\n\t\t\t// Before the first step settles only the live count reads: the counts would say 0 turns 0 steps.\n\t\t\tif (stats.steps === 0) {\n\t\t\t\treturn agentsText === null ? null : (0, react_jsx_runtime.jsx)(PlainPill, {\n\t\t\t\t\tstat: \"activity\",\n\t\t\t\t\ticon,\n\t\t\t\t\t...reading(agentsText)\n\t\t\t\t});\n\t\t\t}\n\t\t\tconst counts = t(\"stats.counts\", {\n\t\t\t\tturns: stats.turns,\n\t\t\t\tsteps: stats.steps\n\t\t\t});\n\t\t\tconst content = {\n\t\t\t\tstat: \"activity\",\n\t\t\t\ticon,\n\t\t\t\t...reading(agentsText, counts, speed)\n\t\t\t};",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.counts': '{turns} 轮 {steps} 步',\n",
            "replace": "  'stats.counts': '{turns} 轮 {steps} 步',\n  'stats.agentsRunning.one': '{count} 个 agent 运行中',\n  'stats.agentsRunning.other': '{count} 个 agent 运行中',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.counts': '{turns} turns {steps} steps',\n",
            "replace": "  'stats.counts': '{turns} turns {steps} steps',\n  'stats.agentsRunning.one': '{count} agent running',\n  'stats.agentsRunning.other': '{count} agents running',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.counts': '{turns}ターン {steps}ステップ',\n",
            "replace": "  'stats.counts': '{turns}ターン {steps}ステップ',\n  'stats.agentsRunning.one': '{count} エージェントが実行中',\n  'stats.agentsRunning.other': '{count} エージェントが実行中',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.counts': '{turns} turnos, {steps} pasos',\n",
            "replace": "  'stats.counts': '{turns} turnos, {steps} pasos',\n  'stats.agentsRunning.one': '{count} agente en ejecución',\n  'stats.agentsRunning.other': '{count} agentes en ejecución',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.counts': '{turns} tours, {steps} étapes',\n",
            "replace": "  'stats.counts': '{turns} tours, {steps} étapes',\n  'stats.agentsRunning.one': '{count} agent en cours d’exécution',\n  'stats.agentsRunning.other': '{count} agents en cours d’exécution',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.counts': '{turns} Runden, {steps} Schritte',\n",
            "replace": "  'stats.counts': '{turns} Runden, {steps} Schritte',\n  'stats.agentsRunning.one': '{count} Agent läuft',\n  'stats.agentsRunning.other': '{count} Agenten laufen',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.counts': 'Ходов: {turns}, шагов: {steps}',\n",
            "replace": "  'stats.counts': 'Ходов: {turns}, шагов: {steps}',\n  'stats.agentsRunning.one': 'Агентов работает: {count}',\n  'stats.agentsRunning.other': 'Агентов работает: {count}',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.counts': '{turns} turnos, {steps} etapas',\n",
            "replace": "  'stats.counts': '{turns} turnos, {steps} etapas',\n  'stats.agentsRunning.one': '{count} agente em execução',\n  'stats.agentsRunning.other': '{count} agentes em execução',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.counts\": \"{turns} 轮 {steps} 步\",\n",
            "replace": "\t\t\t\"stats.counts\": \"{turns} 轮 {steps} 步\",\n\t\t\t\"stats.agentsRunning.one\": \"{count} 个 agent 运行中\",\n\t\t\t\"stats.agentsRunning.other\": \"{count} 个 agent 运行中\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.counts\": \"{turns} turns {steps} steps\",\n",
            "replace": "\t\t\t\"stats.counts\": \"{turns} turns {steps} steps\",\n\t\t\t\"stats.agentsRunning.one\": \"{count} agent running\",\n\t\t\t\"stats.agentsRunning.other\": \"{count} agents running\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.counts\": \"{turns}ターン {steps}ステップ\",\n",
            "replace": "\t\t\t\"stats.counts\": \"{turns}ターン {steps}ステップ\",\n\t\t\t\"stats.agentsRunning.one\": \"{count} エージェントが実行中\",\n\t\t\t\"stats.agentsRunning.other\": \"{count} エージェントが実行中\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.counts\": \"{turns} turnos, {steps} pasos\",\n",
            "replace": "\t\t\t\"stats.counts\": \"{turns} turnos, {steps} pasos\",\n\t\t\t\"stats.agentsRunning.one\": \"{count} agente en ejecución\",\n\t\t\t\"stats.agentsRunning.other\": \"{count} agentes en ejecución\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.counts\": \"{turns} tours, {steps} étapes\",\n",
            "replace": "\t\t\t\"stats.counts\": \"{turns} tours, {steps} étapes\",\n\t\t\t\"stats.agentsRunning.one\": \"{count} agent en cours d’exécution\",\n\t\t\t\"stats.agentsRunning.other\": \"{count} agents en cours d’exécution\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.counts\": \"{turns} Runden, {steps} Schritte\",\n",
            "replace": "\t\t\t\"stats.counts\": \"{turns} Runden, {steps} Schritte\",\n\t\t\t\"stats.agentsRunning.one\": \"{count} Agent läuft\",\n\t\t\t\"stats.agentsRunning.other\": \"{count} Agenten laufen\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.counts\": \"Ходов: {turns}, шагов: {steps}\",\n",
            "replace": "\t\t\t\"stats.counts\": \"Ходов: {turns}, шагов: {steps}\",\n\t\t\t\"stats.agentsRunning.one\": \"Агентов работает: {count}\",\n\t\t\t\"stats.agentsRunning.other\": \"Агентов работает: {count}\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.counts\": \"{turns} turnos, {steps} etapas\",\n",
            "replace": "\t\t\t\"stats.counts\": \"{turns} turnos, {steps} etapas\",\n\t\t\t\"stats.agentsRunning.one\": \"{count} agente em execução\",\n\t\t\t\"stats.agentsRunning.other\": \"{count} agentes em execução\",\n",
        },
    ]
)

# Subagent attribution and invoked-subagent count: the composer pill also
# reads agentActivity.called (the bridge's session-total sub-agent count)
# and the Compact process header keeps a sub-agent's live reading; the
# bridge mirrors a child's tool runs into the parent stream as
# subagent_call rows whose description reads '<child> · <tool>'. Both
# the src and the built bundle carry the same change, plus the reading's
# copy in every dictionary.
VENDOR_PATCHES.extend(
    [
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/chat/StatsPills.tsx"],
            "find": "    /**\n     * The desktop bridge's live agent concurrency (CodeSmith-only, not an\n     * upstream unit): `running` counts the main agent while its turn is open\n     * plus the running sub-agents, `subagents` the sub-agent share alone.\n     */\n    agentActivity: { readonly running: number; readonly subagents: number }",
            "replace": "    /**\n     * The desktop bridge's live agent concurrency (CodeSmith-only, not an\n     * upstream unit): `running` counts the main agent while its turn is open\n     * plus the running sub-agents, `subagents` the sub-agent share alone,\n     * and `called` every sub-agent the session has invoked so far.\n     */\n    agentActivity: { readonly running: number; readonly subagents: number; readonly called: number }",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/chat/StatsPills.tsx"],
            "find": "/**\n * Live agent concurrency (the bridge's `agentActivity`: the main agent while\n * its turn is open plus the running sub-agents; absent at rest), turn and\n * step counts and whole-session speed, opening the time and speed dialog.\n * Compact keeps the live readings (agents, speed).\n */\nexport const ActivityPill = memo(function ActivityPill({ useChat, useProjection, usePerformanceUsage, t }: StatPillProps) {\n  const mode = usePerformanceUsage(value => value)\n  const stats = useSessionStats(useChat, useProjection)\n  const speed = stats.decodeMs > 0 ? decodeSpeed(stats, t) : null\n  const agents = useProjection('agentActivity')?.running ?? 0\n  const agentsText = agents > 0\n    ? t(agents === 1 ? 'stats.agentsRunning.one' : 'stats.agentsRunning.other', { count: agents })\n    : null\n  const icon = <IconGaugeOutlineRegular />\n  if (mode === 'compact') {\n    const live = reading(agentsText, speed)\n    return live.text === '' ? null : <PlainPill stat=\"activity\" icon={icon} {...live} />\n  }\n  // Before the first step settles only the live count reads: the counts would say 0 turns 0 steps.\n  if (stats.steps === 0) {\n    return agentsText === null ? null : <PlainPill stat=\"activity\" icon={icon} {...reading(agentsText)} />\n  }\n  const counts = t('stats.counts', { turns: stats.turns, steps: stats.steps })\n  const content: PillContent = { stat: 'activity', icon, ...reading(agentsText, counts, speed) }",
            "replace": "/**\n * Live agent concurrency (the bridge's `agentActivity`: the main agent while\n * its turn is open plus the running sub-agents; absent at rest) beside how\n * many sub-agents the session has invoked, turn and step counts and\n * whole-session speed, opening the time and speed dialog. Compact keeps the\n * live readings (agents, sub-agent calls, speed).\n */\nexport const ActivityPill = memo(function ActivityPill({ useChat, useProjection, usePerformanceUsage, t }: StatPillProps) {\n  const mode = usePerformanceUsage(value => value)\n  const stats = useSessionStats(useChat, useProjection)\n  const speed = stats.decodeMs > 0 ? decodeSpeed(stats, t) : null\n  const activity = useProjection('agentActivity')\n  const agents = activity?.running ?? 0\n  const agentsText = agents > 0\n    ? t(agents === 1 ? 'stats.agentsRunning.one' : 'stats.agentsRunning.other', { count: agents })\n    : null\n  const called = activity?.called ?? 0\n  const calledText = called > 0 || agents > 0 ? t('stats.subagentsCalled', { count: called }) : null\n  const icon = <IconGaugeOutlineRegular />\n  if (mode === 'compact') {\n    const live = reading(agentsText, calledText, speed)\n    return live.text === '' ? null : <PlainPill stat=\"activity\" icon={icon} {...live} />\n  }\n  // Before the first step settles only the live readings show: the counts would say 0 turns 0 steps.\n  if (stats.steps === 0) {\n    const live = reading(agentsText, calledText)\n    return live.text === '' ? null : <PlainPill stat=\"activity\" icon={icon} {...live} />\n  }\n  const counts = t('stats.counts', { turns: stats.turns, steps: stats.steps })\n  const content: PillContent = { stat: 'activity', icon, ...reading(agentsText, calledText, counts, speed) }",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/chat/ChatGroupSeat.tsx"],
            "find": "  const detailed = usePresentation(policy => data?.closed === false && policy.liveProcessDetail)",
            "replace": "  // Sub-agent activity keeps its reading visible in Compact too, so a child's\n  // call stays attributed while it runs without un-hiding every tool detail.\n  const detailed = usePresentation(policy => data?.closed === false\n    && (policy.liveProcessDetail || data.summary.running === 'subagents'))",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.agentsRunning.other': '{count} 个 agent 运行中',\n",
            "replace": "  'stats.agentsRunning.other': '{count} 个 agent 运行中',\n  'stats.subagentsCalled': '已调用 {count} 次子agent',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.agentsRunning.other\": \"{count} 个 agent 运行中\",\n",
            "replace": "\t\t\t\"stats.agentsRunning.other\": \"{count} 个 agent 运行中\",\n\t\t\t\"stats.subagentsCalled\": \"已调用 {count} 次子agent\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.agentsRunning.other': '{count} agents running',\n",
            "replace": "  'stats.agentsRunning.other': '{count} agents running',\n  'stats.subagentsCalled': '{count} subagent calls',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.agentsRunning.other\": \"{count} agents running\",\n",
            "replace": "\t\t\t\"stats.agentsRunning.other\": \"{count} agents running\",\n\t\t\t\"stats.subagentsCalled\": \"{count} subagent calls\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.agentsRunning.other': '{count} エージェントが実行中',\n",
            "replace": "  'stats.agentsRunning.other': '{count} エージェントが実行中',\n  'stats.subagentsCalled': 'サブエージェント呼び出し {count} 回',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.agentsRunning.other\": \"{count} エージェントが実行中\",\n",
            "replace": "\t\t\t\"stats.agentsRunning.other\": \"{count} エージェントが実行中\",\n\t\t\t\"stats.subagentsCalled\": \"サブエージェント呼び出し {count} 回\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.agentsRunning.other': '{count} agentes en ejecución',\n",
            "replace": "  'stats.agentsRunning.other': '{count} agentes en ejecución',\n  'stats.subagentsCalled': '{count} llamadas a subagentes',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.agentsRunning.other\": \"{count} agentes en ejecución\",\n",
            "replace": "\t\t\t\"stats.agentsRunning.other\": \"{count} agentes en ejecución\",\n\t\t\t\"stats.subagentsCalled\": \"{count} llamadas a subagentes\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.agentsRunning.other': '{count} agents en cours d’exécution',\n",
            "replace": "  'stats.agentsRunning.other': '{count} agents en cours d’exécution',\n  'stats.subagentsCalled': '{count} appels de sous-agent',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.agentsRunning.other\": \"{count} agents en cours d’exécution\",\n",
            "replace": "\t\t\t\"stats.agentsRunning.other\": \"{count} agents en cours d’exécution\",\n\t\t\t\"stats.subagentsCalled\": \"{count} appels de sous-agent\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.agentsRunning.other': '{count} Agenten laufen',\n",
            "replace": "  'stats.agentsRunning.other': '{count} Agenten laufen',\n  'stats.subagentsCalled': '{count} Subagent-Aufrufe',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.agentsRunning.other\": \"{count} Agenten laufen\",\n",
            "replace": "\t\t\t\"stats.agentsRunning.other\": \"{count} Agenten laufen\",\n\t\t\t\"stats.subagentsCalled\": \"{count} Subagent-Aufrufe\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.agentsRunning.other': 'Агентов работает: {count}',\n",
            "replace": "  'stats.agentsRunning.other': 'Агентов работает: {count}',\n  'stats.subagentsCalled': 'Вызовов субагентов: {count}',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.agentsRunning.other\": \"Агентов работает: {count}\",\n",
            "replace": "\t\t\t\"stats.agentsRunning.other\": \"Агентов работает: {count}\",\n\t\t\t\"stats.subagentsCalled\": \"Вызовов субагентов: {count}\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["src/client/locale.ts"],
            "find": "  'stats.agentsRunning.other': '{count} agentes em execução',\n",
            "replace": "  'stats.agentsRunning.other': '{count} agentes em execução',\n  'stats.subagentsCalled': '{count} chamadas de subagente',\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"stats.agentsRunning.other\": \"{count} agentes em execução\",\n",
            "replace": "\t\t\t\"stats.agentsRunning.other\": \"{count} agentes em execução\",\n\t\t\t\"stats.subagentsCalled\": \"{count} chamadas de subagente\",\n",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\tconst ActivityPill = (0, react.memo)(function ActivityPill({ useChat, useProjection, usePerformanceUsage, t }) {\n\t\t\tconst mode = usePerformanceUsage((value) => value);\n\t\t\tconst stats = useSessionStats(useChat, useProjection);\n\t\t\tconst speed = stats.decodeMs > 0 ? decodeSpeed(stats, t) : null;\n\t\t\tconst agents = useProjection(\"agentActivity\")?.running ?? 0;\n\t\t\tconst agentsText = agents > 0 ? t(agents === 1 ? \"stats.agentsRunning.one\" : \"stats.agentsRunning.other\", { count: agents }) : null;\n\t\t\tconst icon = (0, react_jsx_runtime.jsx)(_deepseek_ai_dsh_client_ui_primitives.IconGaugeOutlineRegular, {});\n\t\t\tif (mode === \"compact\") {\n\t\t\t\tconst live = reading(agentsText, speed);\n\t\t\t\treturn live.text === \"\" ? null : (0, react_jsx_runtime.jsx)(PlainPill, {\n\t\t\t\t\tstat: \"activity\",\n\t\t\t\t\ticon,\n\t\t\t\t\t...live\n\t\t\t\t});\n\t\t\t}\n\t\t\t// Before the first step settles only the live count reads: the counts would say 0 turns 0 steps.\n\t\t\tif (stats.steps === 0) {\n\t\t\t\treturn agentsText === null ? null : (0, react_jsx_runtime.jsx)(PlainPill, {\n\t\t\t\t\tstat: \"activity\",\n\t\t\t\t\ticon,\n\t\t\t\t\t...reading(agentsText)\n\t\t\t\t});\n\t\t\t}\n\t\t\tconst counts = t(\"stats.counts\", {\n\t\t\t\tturns: stats.turns,\n\t\t\t\tsteps: stats.steps\n\t\t\t});\n\t\t\tconst content = {\n\t\t\t\tstat: \"activity\",\n\t\t\t\ticon,\n\t\t\t\t...reading(agentsText, counts, speed)\n\t\t\t};",
            "replace": "\t\tconst ActivityPill = (0, react.memo)(function ActivityPill({ useChat, useProjection, usePerformanceUsage, t }) {\n\t\t\tconst mode = usePerformanceUsage((value) => value);\n\t\t\tconst stats = useSessionStats(useChat, useProjection);\n\t\t\tconst speed = stats.decodeMs > 0 ? decodeSpeed(stats, t) : null;\n\t\t\tconst activity = useProjection(\"agentActivity\");\n\t\t\tconst agents = activity?.running ?? 0;\n\t\t\tconst agentsText = agents > 0 ? t(agents === 1 ? \"stats.agentsRunning.one\" : \"stats.agentsRunning.other\", { count: agents }) : null;\n\t\t\tconst called = activity?.called ?? 0;\n\t\t\tconst calledText = called > 0 || agents > 0 ? t(\"stats.subagentsCalled\", { count: called }) : null;\n\t\t\tconst icon = (0, react_jsx_runtime.jsx)(_deepseek_ai_dsh_client_ui_primitives.IconGaugeOutlineRegular, {});\n\t\t\tif (mode === \"compact\") {\n\t\t\t\tconst live = reading(agentsText, calledText, speed);\n\t\t\t\treturn live.text === \"\" ? null : (0, react_jsx_runtime.jsx)(PlainPill, {\n\t\t\t\t\tstat: \"activity\",\n\t\t\t\t\ticon,\n\t\t\t\t\t...live\n\t\t\t\t});\n\t\t\t}\n\t\t\t// Before the first step settles only the live readings show: the counts would say 0 turns 0 steps.\n\t\t\tif (stats.steps === 0) {\n\t\t\t\tconst live = reading(agentsText, calledText);\n\t\t\t\treturn live.text === \"\" ? null : (0, react_jsx_runtime.jsx)(PlainPill, {\n\t\t\t\t\tstat: \"activity\",\n\t\t\t\t\ticon,\n\t\t\t\t\t...live\n\t\t\t\t});\n\t\t\t}\n\t\t\tconst counts = t(\"stats.counts\", {\n\t\t\t\tturns: stats.turns,\n\t\t\t\tsteps: stats.steps\n\t\t\t});\n\t\t\tconst content = {\n\t\t\t\tstat: \"activity\",\n\t\t\t\ticon,\n\t\t\t\t...reading(agentsText, calledText, counts, speed)\n\t\t\t};",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-chat",
            "files": ["lib/client.js"],
            "find": "\t\t\tconst detailed = usePresentation((policy) => data?.closed === false && policy.liveProcessDetail);",
            "replace": "\t\t\tconst detailed = usePresentation((policy) => data?.closed === false && (policy.liveProcessDetail || data.summary.running === \"subagents\"));",
        },
    ]
)

def build_rewrites(checkout: Path) -> list[tuple[str, str]]:
    """The ordered (regex, replacement) table — most specific forms first."""
    return [
        # Build-machine paths baked into bundles as module region ids.
        (re.escape(str(checkout)), "/upstream"),
        # Package scope and the bundler identifiers derived from it.
        (r"@deepseek-ai/dsh-", VENDOR_SCOPE),
        (re.escape(UPSTREAM_SCOPE), VENDOR_SCOPE),
        (r"_deepseek_ai_dsh_", "_codesmith_"),
        (r"_deepseek_ai_", "_codesmith_"),
        # Product names and prose.
        (r"DeepSeek Harness", "CodeSmith"),
        (r"deepseek-harness", "codesmith"),
        (r"deepseek-ai", "codesmith"),
        (r"DeepSeek", "CodeSmith"),
        (r"Deepseek", "Codesmith"),
        (r"DEEPSEEK", "CODESMITH"),
        (r"deepseek", "codesmith"),
        # Hump case the word-boundary rules above miss: locale keys and
        # identifiers (`deepSeekEndpointHint`, `deepSeekAccount`). Both a key
        # and its lookups live in the one pass, so renames stay coherent.
        (r"deepSeek", "codesmith"),
        # Globals (`__DSH_BOOT__`) and env names (`DSH_HOME`) merge into the
        # CODESMITH_ namespace; remaining uppercase/camel forms are prose or
        # identifiers (`isDSHRemoteError`, `parseDshClient`).
        (r"DSH_", "CODESMITH_"),
        (r"DSH", "CodeSmith"),
        (r"Dsh", "CodeSmith"),
        # Lowercase prefix (`--dsh-*` CSS vars, `dsh.` storage keys,
        # `dsh-resource://`, `data-dsh-*`, `\0dsh-css:`): length-preserving.
        # A preceding letter means an English word (hanDSHake, spreaDSHeet).
        (r"(?<![A-Za-z])dsh(?=[-._A-Za-z0-9])", "cds"),
        # The standalone word (`"dsh": {client}` manifest key, `pkg.dsh`,
        # "dsh web" prose).
        (r"(?<![A-Za-z0-9_$])dsh(?![A-Za-z0-9_$])", "codesmith"),
    ]


# Brand tokens that must not survive the rewrite (validated on every output).
BRAND_RESIDUE = re.compile(r"(?i:deepseek)|DSH|Dsh|(?<![A-Za-z])dsh")


class Rewriter:
    def __init__(self, rewrites: list[tuple[str, str]]) -> None:
        self.rules = [(re.compile(pattern), pattern, replacement)
                      for pattern, replacement in rewrites]

    def text(self, text: str, counts: Counter | None = None) -> str:
        for regex, pattern, replacement in self.rules:
            text, n = regex.subn(replacement, text)
            if n and counts is not None:
                counts[pattern] += n
        return text

    def name(self, upstream: str) -> str:
        name = self.text(upstream)
        if not name.startswith(VENDOR_SCOPE) or BRAND_RESIDUE.search(name):
            raise SystemExit(f"vendor: cannot rebrand package name {upstream!r} (got {name!r})")
        return name


def scan_packages(checkout: Path) -> dict[str, Path]:
    """Map upstream package name -> checkout directory."""
    found: dict[str, Path] = {}
    for root in SCAN_ROOTS:
        base = checkout / root
        if not base.is_dir():
            continue
        # A root may name one package directory (its package.json is the only
        # candidate) or a tree of packages.
        manifests = [base / "package.json"] if (base / "package.json").is_file() \
            else list(base.glob("*/package.json"))
        for pkg_json in manifests:
            try:
                name = json.loads(pkg_json.read_text(encoding="utf-8")).get("name", "")
            except json.JSONDecodeError:
                continue
            if name.startswith(UPSTREAM_SCOPE):
                found[name] = pkg_json.parent
    return found


def closure_of(packages: dict[str, Path], entries: list[str]) -> tuple[list[str], dict[str, list[str]]]:
    """Expand entries over scoped deps, peerDeps and the client inject lists.

    Returns (ordered closure, edges). Deps outside `packages` (npm registry
    packages or the shared modules table) are not followed; they are either
    bundled into each lib/client.browser.js by the upstream build or provided
    host-side through the static modules seed.
    """
    edges: dict[str, list[str]] = {}
    seen: set[str] = set()
    order: list[str] = []
    stack = list(reversed(entries))
    while stack:
        name = stack.pop()
        if name in seen or name not in packages:
            continue
        seen.add(name)
        order.append(name)
        pkg = json.loads((packages[name] / "package.json").read_text(encoding="utf-8"))
        deps: set[str] = set()
        # Library rows (no client plugin face) are consumed through the shell
        # bundle's own imports, so their build-time devDependencies are
        # runtime edges here and must be followed; plugin rows never are (the
        # classic bundles carry or resolve them through the module table).
        follow_dev = "client" not in (pkg.get("dsh") or {})
        keys = ("dependencies", "peerDependencies", "optionalDependencies")
        if follow_dev:
            keys = (*keys, "devDependencies")
        for key in keys:
            deps.update(d for d in pkg.get(key, {}) if d.startswith(UPSTREAM_SCOPE))
        inject = pkg.get("dsh", {}).get("client", {}).get("inject", [])
        deps.update(inject)
        edges[name] = sorted(deps)
        stack.extend(reversed(sorted(deps)))
    return order, edges


def collect_files(src: Path) -> dict[str, bytes]:
    """Upstream payload of one package (package.json handled separately)."""
    skip_dirs = {"node_modules", "tests", "dist"}
    files: dict[str, bytes] = {}
    for copy_name in COPY_NAMES:
        path = src / copy_name
        if copy_name == "package.json" or not path.exists():
            continue
        if path.is_file():
            files[copy_name] = path.read_bytes()
            continue
        for dirpath, dirnames, filenames in os.walk(path):
            dirnames[:] = sorted(d for d in dirnames if d not in skip_dirs)
            for filename in sorted(filenames):
                if filename.endswith((".map", ".tsbuildinfo")):
                    continue
                f = Path(dirpath) / filename
                data = f.read_bytes()
                if filename.endswith((".js", ".mjs", ".cjs")):
                    data = SOURCEMAP_TRAILER.sub(b"", data)
                files[str(f.relative_to(src))] = data
    return files


def vendored_package_json(src: Path, vendored: set[str]) -> tuple[bytes, list[str]]:
    """package.json minus unvendored scoped deps and npm publish metadata."""
    pkg = json.loads((src / "package.json").read_text(encoding="utf-8"))
    pruned: list[str] = []
    # Prune scoped deps that are not vendored: they are build-time / type-only
    # edges upstream (the runtime classic bundles carry what they need);
    # leaving them in would make this subtree uninstallable.
    for key in ("dependencies", "peerDependencies", "optionalDependencies", "devDependencies"):
        deps = pkg.get(key)
        if not deps:
            continue
        for dep in [d for d in deps if d.startswith(UPSTREAM_SCOPE) and d not in vendored]:
            del deps[dep]
            pruned.append(f"{key}:{dep}")
    for field in PUBLISH_FIELDS:
        pkg.pop(field, None)
    return json.dumps(pkg, indent=2, ensure_ascii=False).encode() + b"\n", pruned


# CodeSmith: the Models page's custom-API protocol picker names the four
# protocols the bridge's `llm-pi-ai` schema union lists (DESKTOP.md, desktop
# `host::llm`; `CustomApi` in crates/config). Upstream names three; the fourth —
# Google Gemini, the `google-gemini` backend — would otherwise show its raw
# identifier in the picker. The label key joins the identifier table and every
# copy dictionary (the brand reads the same in each language); the `lib`
# entries are the built bundle's spelling, applied to src and lib alike.
VENDOR_PATCHES.extend(
    [
        {
            "package": "@deepseek-ai/dsh-client-ui-settings-models",
            "files": ["src/client/protocol-label.ts"],
            "find": "  'anthropic-messages': 'protocolAnthropicMessages',\n}",
            "replace": "  'anthropic-messages': 'protocolAnthropicMessages',\n  'google-gemini': 'protocolGoogleGemini',\n}",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-settings-models",
            "files": ["lib/types/client/protocol-label.js"],
            "find": "    'anthropic-messages': 'protocolAnthropicMessages',\n};",
            "replace": "    'anthropic-messages': 'protocolAnthropicMessages',\n    'google-gemini': 'protocolGoogleGemini',\n};",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-settings-models",
            "files": ["lib/client.js"],
            "find": "\t\t\t\"anthropic-messages\": \"protocolAnthropicMessages\"\n\t\t};",
            "replace": "\t\t\t\"anthropic-messages\": \"protocolAnthropicMessages\",\n\t\t\t\"google-gemini\": \"protocolGoogleGemini\"\n\t\t};",
        },
        {
            "package": "@deepseek-ai/dsh-client-ui-settings-models",
            "files": ["lib/types/client/locales.d.ts"],
            "find": "    protocolAnthropicMessages: string;\n",
            "replace": "    protocolAnthropicMessages: string;\n    protocolGoogleGemini: string;\n",
        },
    ]
)
# The dictionaries: each language's Anthropic Messages entry, in the three
# spellings the vendored tree carries (source, tsc output, bundle); the ja
# dictionary quotes its keys, in each file's own quote style.
for _rel, _indent, _quote, _quoted_key in (
    ("src/client/locales.ts", "  ", "'", "'protocolAnthropicMessages'"),
    ("lib/types/client/locales.js", "    ", "'", "'protocolAnthropicMessages'"),
    ("lib/client.js", "\t\t\t", '"', '"protocolAnthropicMessages"'),
):
    for _label, _key in (
        ("Anthropic Messages", "protocolAnthropicMessages"),
        ("Anthropic Messages", _quoted_key),
        ("Mensajes antrópicos", "protocolAnthropicMessages"),
        ("Messages anthropiques", "protocolAnthropicMessages"),
        ("Anthropische Botschaften", "protocolAnthropicMessages"),
        ("Антропные сообщения", "protocolAnthropicMessages"),
        ("Mensagens Antrópicas", "protocolAnthropicMessages"),
    ):
        _new_key = _key.replace("protocolAnthropicMessages", "protocolGoogleGemini")
        VENDOR_PATCHES.append(
            {
                "package": "@deepseek-ai/dsh-client-ui-settings-models",
                "files": [_rel],
                "find": f"{_indent}{_key}: {_quote}{_label}{_quote},\n",
                "replace": f"{_indent}{_key}: {_quote}{_label}{_quote},\n"
                           f"{_indent}{_new_key}: {_quote}Google Gemini{_quote},\n",
            }
        )
del _rel, _indent, _quote, _quoted_key, _label, _key, _new_key


def apply_patches(name: str, files: dict[str, bytes], pkg_dir: Path) -> list[str]:
    patched: list[str] = []
    for patch in VENDOR_PATCHES:
        if patch["package"] != name:
            continue
        for rel in patch["files"]:
            if rel not in files:
                continue
            data = files[rel].decode("utf-8")
            if patch["find"] not in data:
                raise SystemExit(
                    f"vendor patch: {patch['find']!r} not found in {pkg_dir / rel} — "
                    "upstream changed; update VENDOR_PATCHES")
            files[rel] = data.replace(patch["find"], patch["replace"]).encode("utf-8")
            patched.append(rel)
    return patched


def rebrand_files(files: dict[str, bytes], rewriter: Rewriter, counts: Counter, pkg_dir: Path) -> None:
    branded: dict[str, bytes] = {}
    for rel, data in files.items():
        if Path(rel).name in VERBATIM_NAMES or Path(rel).suffix not in TEXT_SUFFIXES:
            continue
        text = rewriter.text(data.decode("utf-8"), counts)
        residue = BRAND_RESIDUE.search(text)
        if residue:
            start = max(0, residue.start() - 40)
            raise SystemExit(
                f"vendor: rewrite table left brand text in {pkg_dir / rel}: "
                f"…{text[start:residue.end() + 40]!r}… — extend build_rewrites")
        branded[rel] = text.encode("utf-8")
    # A branded file name (upstream `DeepSeekModelsEditor.tsx`) is rewritten by
    # the SAME table that rewrites the import specifiers naming it, so the
    # renamed file and its renamed importers stay in lockstep.
    renamed = {rewriter.text(rel): data for rel, data in branded.items()}
    for rel, data in renamed.items():
        if BRAND_RESIDUE.search(rel):
            raise SystemExit(f"vendor: rewrite table left brand text in a file path: {pkg_dir / rel}")
    files.update(renamed)
    for rel in branded.keys() - renamed.keys():
        del files[rel]


def sync_tree(desired: dict[Path, bytes], managed: list[Path], legacy: list[Path]) -> tuple[int, int]:
    """Write changed files, prune stale ones under `managed`, drop `legacy` trees.

    pnpm-owned `node_modules` directories inside package dirs are left alone.
    """
    written = removed = 0
    for path, data in desired.items():
        if path.is_file() and path.read_bytes() == data:
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        written += 1
    for root in managed:
        if not root.is_dir():
            continue
        for dirpath, dirnames, filenames in os.walk(root, topdown=False):
            if "node_modules" in Path(dirpath).relative_to(root).parts:
                continue
            for filename in filenames:
                f = Path(dirpath) / filename
                if f not in desired:
                    f.unlink()
                    removed += 1
            if Path(dirpath) != root and not any(Path(dirpath).iterdir()):
                Path(dirpath).rmdir()
    for root in legacy:
        if root.is_dir():
            removed += sum(len(fs) for _, _, fs in os.walk(root))
            shutil.rmtree(root)
    return written, removed


def notices_text(checkout: Path, commit: str) -> str:
    license_path = checkout / "LICENSE"
    if not license_path.is_file():
        raise SystemExit(f"vendor: upstream LICENSE missing at {license_path}")
    return (
        "# Third-party notices\n\n"
        "The packages under this directory are vendored from DeepSeek Harness\n"
        f"(source checkout `{checkout}`, commit `{commit}`), MIT licensed.\n"
        "They were copied from the upstream build output and mechanically\n"
        "rebranded by `desktop/scripts/vendor_client.py` (package scope,\n"
        "globals, CSS/DOM prefixes and product copy; the rewrite table is\n"
        "recorded in VENDOR.json). Packages that ship their own LICENSE file\n"
        "keep it verbatim.\n\n"
        "## DeepSeek Harness license\n\n"
        "```\n" + license_path.read_text(encoding="utf-8").rstrip("\n") + "\n```\n"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--upstream", "--dsh", dest="upstream", default=os.environ.get(
        "CODESMITH_DESKTOP_UPSTREAM", "/Users/xinyiqi/Dev/TypeScript/deepseek-harness"),
        help="upstream client checkout (env CODESMITH_DESKTOP_UPSTREAM)")
    parser.add_argument("--out", default=str(Path(__file__).resolve().parent.parent
                                             / "ui" / "vendor"))
    args = parser.parse_args()
    checkout = Path(args.upstream).resolve()
    out = Path(args.out).resolve()
    if not checkout.is_dir():
        print(f"vendor: upstream checkout not found: {checkout}", file=sys.stderr)
        return 1

    commit = subprocess.run(["git", "-C", str(checkout), "rev-parse", "HEAD"],
                            capture_output=True, text=True, check=True).stdout.strip()

    packages = scan_packages(checkout)
    missing_entries = [e for e in [*REQUIRED_ENTRIES, *EXTRA_UI_ENTRIES] if e not in packages]
    if missing_entries:
        print(f"vendor: entries missing from checkout: {missing_entries}", file=sys.stderr)
        return 1
    order, edges = closure_of(packages, [*SEED_LIBRARY_ENTRIES, *REQUIRED_ENTRIES, *EXTRA_UI_ENTRIES])

    unbuilt = [n for n in order if not (packages[n] / "lib").is_dir()]
    if unbuilt:
        print(f"vendor: packages have no lib/ (run `pnpm run build:lib:client` in the "
              f"checkout first): {unbuilt}", file=sys.stderr)
        return 1

    rewrites = build_rewrites(checkout)
    rewriter = Rewriter(rewrites)
    names = {name: rewriter.name(name) for name in order}
    if len(set(names.values())) != len(names):
        raise SystemExit(f"vendor: rebranded package names collide: {sorted(names.values())}")

    vendored = set(order)
    desired: dict[Path, bytes] = {}
    records: dict[str, dict] = {}
    for name in order:
        src = packages[name]
        files = collect_files(src)
        files["package.json"], pruned = vendored_package_json(src, vendored)
        patched = apply_patches(name, files, src)
        counts: Counter = Counter()
        rebrand_files(files, rewriter, counts, src)
        dst = out / names[name]
        for rel, data in files.items():
            desired[dst / rel] = data
        pkg = json.loads((src / "package.json").read_text(encoding="utf-8"))
        records[names[name]] = {
            "upstream": name,
            "dir": str(src.relative_to(checkout)),
            "entry": "client.browser.js" if (src / "lib" / "client.browser.js").exists() else "client.js",
            "plugin": "client" in (pkg.get("dsh") or {}),
            "files": {rel: hashlib.sha256(data).hexdigest() for rel, data in sorted(files.items())},
            "deps": [rewriter.name(dep) for dep in edges[name]],
            "pruned_deps": sorted(pruned),
            "patched_files": sorted(patched),
            "rewritten": sum(counts.values()),
        }

    manifest = {
        "source": str(checkout),
        "source_commit": commit,
        "rewrites": [list(rule) for rule in rewrites],
        "packages": records,
    }
    desired[out / "VENDOR.json"] = (json.dumps(manifest, indent=1, sort_keys=True, ensure_ascii=False)
                                    + "\n").encode("utf-8")
    desired[out / "THIRD_PARTY_NOTICES.md"] = notices_text(checkout, commit).encode("utf-8")

    written, removed = sync_tree(desired,
                                 managed=[out / VENDOR_SCOPE.rstrip("/")],
                                 legacy=[out / UPSTREAM_SCOPE.rstrip("/")])
    if written == 0 and removed == 0:
        print(f"vendor: up to date at {commit[:12]} ({len(order)} packages)")
    else:
        print(f"vendor: {len(order)} packages at {commit[:12]} -> {out} "
              f"({written} written, {removed} removed)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
