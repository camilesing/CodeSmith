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
    # reads pick it up, so the badge shows the CLI version. The lib finds
    # anchor on the stamped literals of the pinned upstream build; a rebuild
    # changes the stamp and fails loud here (update the literals then).
    {
        "package": "@deepseek-ai/dsh-client-ui-sidebar",
        "files": ["src/client/SidebarRoot.tsx"],
        "find": "const version = process.env.DSH_CLIENT_VERSION",
        "replace": "const version = (globalThis as { __CODESMITH_CLIENT_VERSION__?: string }).__CODESMITH_CLIENT_VERSION__",
    },
    {
        "package": "@deepseek-ai/dsh-client-ui-sidebar",
        "files": ["lib/client.js"],
        "find": 'return `0.2.2-alpha.3-8bd0733` + ({}.DSH_CLIENT_GIT_DIRTY === "true" ? "-dirty" : "");',
        "replace": "return globalThis.__CODESMITH_CLIENT_VERSION__;",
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
