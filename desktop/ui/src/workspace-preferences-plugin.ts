/**
 * Workspace preferences: the「偏好设置 / Preferences」entry of a
 * workspace row's `...` menu (right after Rename) and the dialog it opens.
 *
 * A workspace may pin its own main model (the one its sessions run on) and
 * worker model (the one their executing sub-agents run on); each defaults to
 * "follow the global config". The preference is keyed by the workspace's
 * canonical absolute path in `~/.codesmith/state.db`'s `workspace_models`
 * table (the CLI's `/space-main-model` / `/space-assistant-model` write the
 * same table, through the runtime's `GET/PUT /v1/workspace/models`), and the
 * bridge owns applying
 * it: `workspace/setModels` (host/workspace.rs) stores it and moves every
 * session the workspace groups onto it (the runtime keeps one model per
 * thread), and `session/create` births new sessions on it.
 *
 * Reads: `workspace/models` for the stored preference and
 * `session/modelCatalog` for the dropdowns. Both selects are strict — no free
 * text: the runtime routes the id, so a value the catalog does not list
 * could not be served (the same rule as the preset center's model dials).
 *
 * A static module loaded through the vendored module table: `create`
 * receives the loader's `load`, so React and the primitives are the
 * client's own instances. The menu entry rides the vendored context-menu
 * registry (`target: 'workspace'`, order 150 — between Rename (100) and
 * Show in Finder (200)); the dialog is a `shell.overlay` occupant.
 */

type Load = (spec: string) => unknown

interface RpcResult {
  ok: boolean
  value?: unknown
  error?: { code: string; message: string }
}

interface RpcLike {
  call: (channel: string, endpoint: string, payload?: unknown, signal?: AbortSignal) => Promise<RpcResult>
}

interface MenuAction {
  id: string
  label: string
  icon?: { key: string }
  run?: () => void | Promise<void>
}

interface ContextMenusService {
  register: (input: {
    id: string
    target: 'workspace'
    order: number
    resolve: (
      target: { workspaceId: string; path: string; displayTitle: string },
      signal: AbortSignal,
    ) => MenuAction[] | Promise<MenuAction[]>
  }) => () => void
}

interface RemoteAccessService {
  source: (kind: string, id: string, action: string) => { getSnapshot: () => boolean }
}

interface SlotsService {
  inject: (slot: string, register: () => unknown) => unknown
  register: (definition: Record<string, unknown>, component: (props: any) => unknown) => unknown
}

interface LocaleService {
  register: (ns: string, locale: string, dict: Record<string, string>) => unknown
  bind?: (ns: string) => (key: string, params?: Record<string, string | number>) => string
}

interface PluginContext {
  slots: SlotsService
  locale: LocaleService
  contextMenus: ContextMenusService
  remoteAccess: RemoteAccessService
  effect?: (fn: () => unknown, label: string) => unknown
}

interface SnapshotStore<T> {
  getSnapshot: () => T
  subscribe: (listener: () => void) => () => void
  set: (value: T) => void
}

// --- wire types (mirror desktop/src-tauri/src/host/workspace.rs, camelCase) ---

interface WorkspaceModels {
  mainModel: string | null
  workerModel: string | null
}

interface ModelsValue {
  workspaceId: string
  path: string
  models: WorkspaceModels | null
}

/** One `session/modelCatalog` group: a route and the models it serves. */
interface CatalogGroup {
  id: string
  name: string
  models: { id: string; name: string }[]
}

interface Catalog {
  default: { provider: string; model: string } | null
  groups: CatalogGroup[]
}

/** The dialog's target: the row the menu was raised on. */
interface Target {
  workspaceId: string
  title: string
  path: string
}

const NS = 'workspacePrefs'

const EN: Record<string, string> = {
  menu: 'Preferences',
  title: 'Workspace preferences',
  desc: 'Models for “{name}”. A set model wins over the global config for every session in this workspace, existing ones included; choose “Follow the global config” to hand them back.',
  main: 'Main model',
  mainDesc: 'The model this workspace’s sessions run on.',
  worker: 'Worker model',
  workerDesc: 'The model executing sub-agents in those sessions run on.',
  inherit: 'Follow the global config',
  inheritDefault: 'Follow the global config ({model})',
  outsideCatalog: '{model} (not in the catalog)',
  catalogEmpty: 'The model catalog is empty — add models on the Models page first.',
  loading: 'Loading…',
  path: 'Path',
  save: 'Save',
  cancel: 'Cancel',
  saving: 'Saving…',
  loadFailed: 'Could not read the workspace: {message}',
  saveFailed: 'Could not save: {message}',
}

const ZH: Record<string, string> = {
  menu: '偏好设置',
  title: '工作区偏好设置',
  desc: '「{name}」使用的模型。设置后，该工作区下的所有会话（含已有会话）优先使用这里的模型而不是全局配置；选回「跟随全局配置」即交还给全局。',
  main: '主模型',
  mainDesc: '该工作区的会话使用的模型。',
  worker: '副模型',
  workerDesc: '这些会话里执行型子代理使用的模型。',
  inherit: '跟随全局配置',
  inheritDefault: '跟随全局配置（{model}）',
  outsideCatalog: '{model}（不在目录中）',
  catalogEmpty: '模型目录为空——请先在「模型」页添加模型。',
  loading: '加载中…',
  path: '路径',
  save: '保存',
  cancel: '取消',
  saving: '保存中…',
  loadFailed: '读取工作区失败：{message}',
  saveFailed: '保存失败：{message}',
}

const CSS = `
.cds-wp-desc { margin: 0 0 14px; color: var(--dsw-alias-label-secondary); font-size: 12px; line-height: 18px; }
.cds-wp-path { margin: 0 0 14px; color: var(--dsw-alias-label-tertiary); font-size: 11px; line-height: 16px; word-break: break-all; }
.cds-wp-path b { font-weight: 500; color: var(--dsw-alias-label-secondary); margin-right: 6px; }
.cds-wp-row { display: flex; flex-direction: column; gap: 3px; margin: 0 0 12px; }
.cds-wp-row:last-of-type { margin-bottom: 0; }
.cds-wp-label { color: var(--dsw-alias-label-primary); font-size: 13px; }
.cds-wp-hint { color: var(--dsw-alias-label-tertiary); font-size: 11px; line-height: 15px; }
.cds-wp-select { padding: 4px 8px; border: 1px solid var(--dsw-alias-line-2, rgba(128,128,128,.4)); border-radius: var(--dsw-radius-sm); background: transparent; color: var(--dsw-alias-label-primary); font-size: 12px; min-width: 0; width: 100%; }
.cds-wp-select:disabled { opacity: .6; }
.cds-wp-status { margin: 0; color: var(--dsw-alias-label-tertiary); font-size: 12px; line-height: 17px; }
.cds-wp-error { margin: 0; color: var(--dsw-alias-label-danger, #d5484f); font-size: 12px; line-height: 17px; }
`

function installStyles(): void {
  if (document.querySelector('style[data-codesmith-workspace-preferences]') !== null) return
  const style = document.createElement('style')
  style.dataset.codesmithWorkspacePreferences = 'true'
  style.textContent = CSS
  document.head.appendChild(style)
}

/** A model id as the wire carries it: trimmed, blank = follow the global config. */
function modelOf(draft: string): string | null {
  const trimmed = draft.trim()
  return trimmed === '' ? null : trimmed
}

/** Create the plugin body with the loader's shared module table. */
export function create(load: Load): { inject: string[]; apply: (ctx: PluginContext) => void } {
  return {
    inject: ['slots', 'locale', 'contextMenus', 'remoteAccess'],
    apply(ctx) {
      const React = load('react') as any
      const { useState, useEffect, useSyncExternalStore } = React
      const primitives = load('@codesmith/client-ui-primitives') as any
      const { Button, Modal, IconSettingsOutlineRegular } = primitives
      const { createSnapshotStore } = load('@codesmith/client-store') as any

      installStyles()

      const transport = (
        globalThis as { __CODESMITH_TRANSPORT__?: { rpc?: RpcLike } }
      ).__CODESMITH_TRANSPORT__
      const rpc = transport?.rpc
      // The bridge carrier REJECTS on a transport failure and resolves
      // `{ ok: false }` for RPC-level errors; every outcome resolves here so
      // the dialog's error branches always run.
      const call = async (endpoint: string, args: unknown): Promise<RpcResult> => {
        if (rpc === undefined) {
          return { ok: false, error: { code: 'offline', message: 'bridge transport unavailable' } }
        }
        try {
          return await rpc.call('unary', endpoint, endpoint.startsWith('workspace/') ? { args } : args)
        } catch (error) {
          return { ok: false, error: { code: 'gateway/unreachable', message: String(error) } }
        }
      }

      const effect = (ctx as { effect?: PluginContext['effect'] }).effect
      const registerLocale = (locale: string, dict: Record<string, string>): void => {
        if (typeof effect === 'function') {
          effect.call(ctx, () => ctx.locale.register(NS, locale, dict), `workspace-preferences: ${locale}`)
        } else {
          ctx.locale.register(NS, locale, dict)
        }
      }
      registerLocale('en', EN)
      registerLocale('zh', ZH)
      const bound =
        typeof ctx.locale.bind === 'function'
          ? ctx.locale.bind(NS)
          : (key: string) => key
      const t = (key: string, params?: Record<string, string | number>): string => {
        const text = bound(key, params)
        return text === key ? (EN[key] ?? key) : text
      }

      // The pending dialog: set by the menu entry, cleared by the dialog.
      const request = createSnapshotStore(null) as SnapshotStore<Target | null>

      function ModelSelect(props: {
        label: string
        hint: string
        value: string
        onChange: (value: string) => void
        disabled: boolean
        catalog: Catalog | null
      }) {
        const inheritLabel = props.catalog?.default
          ? t('inheritDefault', { model: props.catalog.default.model })
          : t('inherit')
        const listed = new Set<string>()
        const groups =
          props.catalog?.groups.map(group =>
            React.createElement(
              'optgroup',
              { key: group.id, label: group.name },
              group.models.map(model => {
                listed.add(model.id)
                return React.createElement('option', { key: model.id, value: model.id }, model.name ?? model.id)
              }),
            ),
          ) ?? []
        // A stored id the catalog does not list stays selectable, so the
        // control shows the stored state instead of silently reading as
        // "follow the global config".
        const orphan =
          props.value !== '' && !listed.has(props.value)
            ? [React.createElement('option', { key: props.value, value: props.value }, t('outsideCatalog', { model: props.value }))]
            : []
        return React.createElement(
          'div',
          { className: 'cds-wp-row' },
          React.createElement('label', { className: 'cds-wp-label' }, props.label),
          React.createElement(
            'select',
            {
              className: 'cds-wp-select',
              'aria-label': props.label,
              value: props.value,
              disabled: props.disabled,
              onChange: (event: { target: { value: string } }) => props.onChange(event.target.value),
            },
            React.createElement('option', { value: '' }, inheritLabel),
            ...orphan,
            ...groups,
          ),
          React.createElement('span', { className: 'cds-wp-hint' }, props.hint),
        )
      }

      // The `shell.overlay` occupant mounts once at boot and stays mounted, so
      // it renders nothing while no request is pending and otherwise one form
      // keyed by workspace id: a new target is a new component instance whose
      // mount loads once (the vendored SessionRenameDialog's shape). A single
      // always-mounted body with a `[]`-deps load ran once at boot, found no
      // target, and never ran again — the dialog sat on “Loading…” for good.
      function PreferencesDialog() {
        const target = useSyncExternalStore(request.subscribe, request.getSnapshot)
        if (target === null) return null
        return React.createElement(PreferencesForm, { key: target.workspaceId, target })
      }

      /** One open's dialog: the drafts, catalog, and error state die with it. */
      function PreferencesForm({ target }: { target: Target }) {
        const [status, setStatus] = useState('loading')
        const [error, setError] = useState(null)
        const [catalog, setCatalog] = useState(null)
        const [mainDraft, setMainDraft] = useState('')
        const [workerDraft, setWorkerDraft] = useState('')
        const [saving, setSaving] = useState(false)

        useEffect(() => {
          let cancelled = false
          setStatus('loading')
          setError(null)
          setSaving(false)
          void (async () => {
            const [stored, listed] = await Promise.all([
              call('workspace/models', { request: { workspaceId: target.workspaceId } }),
              call('session/modelCatalog', {}),
            ])
            if (cancelled) return
            if (!stored.ok) {
              setStatus('error')
              setError(t('loadFailed', { message: stored.error?.message ?? 'unknown' }))
              return
            }
            const value = stored.value as ModelsValue
            setMainDraft(value.models?.mainModel ?? '')
            setWorkerDraft(value.models?.workerModel ?? '')
            setCatalog(listed.ok ? (listed.value as Catalog) : null)
            setStatus('ready')
          })()
          return () => {
            cancelled = true
          }
          // Keyed by workspace id (see PreferencesDialog): load once per open.
          // eslint-disable-next-line react-hooks/exhaustive-deps
        }, [])

        const close = (): void => {
          if (saving) return
          request.set(null)
        }
        const save = (): void => {
          if (saving) return
          setSaving(true)
          setError(null)
          void call('workspace/setModels', {
            workspaceId: target.workspaceId,
            mainModel: modelOf(mainDraft),
            workerModel: modelOf(workerDraft),
          }).then(result => {
            setSaving(false)
            if (result.ok) request.set(null)
            else setError(t('saveFailed', { message: result.error?.message ?? 'unknown' }))
          })
        }

        return React.createElement(
          Modal,
          {
            open: true,
            onClose: close,
            closeLabel: t('cancel'),
            title: t('title'),
            description: t('desc', { name: target.title }),
            footer: React.createElement(
              React.Fragment,
              null,
              React.createElement(Button, { variant: 'outline', disabled: saving, onClick: close }, t('cancel')),
              React.createElement(
                Button,
                { variant: 'primary', disabled: saving || status !== 'ready', onClick: save },
                saving ? t('saving') : t('save'),
              ),
            ),
          },
          React.createElement(
            'div',
            null,
            React.createElement(
              'p',
              { className: 'cds-wp-path' },
              React.createElement('b', null, `${t('path')}:`),
              target.path,
            ),
            status === 'loading' && React.createElement('p', { className: 'cds-wp-status' }, t('loading')),
            status === 'error' && React.createElement('p', { className: 'cds-wp-error', role: 'alert' }, error),
            status === 'ready' &&
              React.createElement(
                React.Fragment,
                null,
                catalog !== null && catalog.groups.every((group: CatalogGroup) => group.models.length === 0) &&
                  React.createElement('p', { className: 'cds-wp-status' }, t('catalogEmpty')),
                React.createElement(ModelSelect, {
                  label: t('main'),
                  hint: t('mainDesc'),
                  value: mainDraft,
                  onChange: setMainDraft,
                  disabled: saving,
                  catalog,
                }),
                React.createElement(ModelSelect, {
                  label: t('worker'),
                  hint: t('workerDesc'),
                  value: workerDraft,
                  onChange: setWorkerDraft,
                  disabled: saving,
                  catalog,
                }),
              ),
            error !== null && status === 'ready' &&
              React.createElement('p', { className: 'cds-wp-error', role: 'alert' }, error),
          ),
        )
      }

      // Right after Rename (100) and before Show in Finder (200). The
      // access gate is the write endpoint's grant: the owning desktop answers
      // true; a remote peer sees the entry only when granted it.
      if (typeof effect === 'function') {
        effect.call(
          ctx,
          () =>
            ctx.contextMenus.register({
              id: 'workspace.preferences',
              target: 'workspace',
              order: 150,
              resolve: ({ workspaceId, path, displayTitle }) =>
                ctx.remoteAccess.source('workspace', workspaceId, 'workspace/setModels').getSnapshot()
                  ? [
                      {
                        id: 'preferences',
                        label: t('menu'),
                        icon: { key: 'workspace.preferences' },
                        run: () => {
                          request.set({ workspaceId, title: displayTitle, path })
                        },
                      },
                    ]
                  : [],
            }),
          'workspace-preferences: menu action',
        )
      } else {
        ctx.contextMenus.register({
          id: 'workspace.preferences',
          target: 'workspace',
          order: 150,
          resolve: ({ workspaceId, path, displayTitle }) => [
            {
              id: 'preferences',
              label: t('menu'),
              icon: { key: 'workspace.preferences' },
              run: () => {
                request.set({ workspaceId, title: displayTitle, path })
              },
            },
          ],
        })
      }
      ctx.slots.inject('contextMenu.icon', () =>
        ctx.slots.register(
          { name: 'contextMenu.icon', key: 'workspace.preferences' },
          IconSettingsOutlineRegular,
        ),
      )
      ctx.slots.inject('shell.overlay', () =>
        ctx.slots.register({ name: 'shell.overlay', id: 'workspace.preferences' }, PreferencesDialog),
      )
    },
  }
}
