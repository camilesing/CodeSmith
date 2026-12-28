/**
 * The「内置浏览器 / Built-in browser」row of Settings → General: the
 * `[features] browser` flag (the `browser` tool, a headless Chromium the agent
 * drives) as a Switch.
 *
 * The flag is preset-governed — off in `simple` and `full`, on in
 * `experiment` — so the row rides the preset center's existing data path
 * instead of a settings namespace: `agentPresets/describe` (bridge → runtime
 * `GET /v1/presets`) names the effective value (an explicit config.toml key,
 * else the selected preset's baseline, else the registry default), and
 * `agentPresets/apply` writes the explicit key into config.toml — the same
 * `set` op the Presets page issues for `features.browser`. The backend reads
 * config.toml at startup, so a change is pending until restart (the Presets
 * page's `restartPending`); the row says so beside the switch. Nothing in
 * the vendored tree changes with this row: it registers from first-party
 * code as a `settings.general.item` (order 16, right after developer tools).
 *
 * A static module loaded through the vendored module table: `create`
 * receives the loader's `load`, so React and the primitives are the
 * client's own instances.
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

interface LocaleService {
  register: (ns: string, locale: string, dict: Record<string, string>) => unknown
  bind?: (ns: string) => (key: string, params?: Record<string, string | number>) => string
}

interface SlotsService {
  inject: (slot: string, register: () => unknown) => unknown
  register: (definition: Record<string, unknown>, component: (props: any) => unknown) => unknown
}

interface PluginContext {
  slots: SlotsService
  locale: LocaleService
  effect?: (fn: () => unknown, label: string) => unknown
}

// --- wire types (mirror crates/cli/src/preset_center.rs, camelCase serde) ---

/** One catalog key of the preset snapshot. */
interface KeyState {
  path: string
  value: unknown
  default: unknown
  set: boolean
  source: 'explicit-file' | 'explicit-other' | 'baseline' | 'default'
}

interface Snapshot {
  keys: KeyState[]
  selection: { selected: string; selectedSource: string; effective: string; deviated: string[] }
  restartPending: boolean
}

type Op = { op: 'selectPreset'; name: string } | { op: 'set'; path: string; value: unknown } | { op: 'unset'; path: string }

const NS = 'browserSetting'
/** The preset-center path of the `[features] browser` key. */
const KEY = 'features.browser'

const EN: Record<string, string> = {
  title: 'Built-in browser (experimental)',
  description:
    'Lets the agent browse with a headless Chromium: navigate, read page snapshots, click, type, screenshot. Needs Chrome, Chromium or Edge on this machine. On by default in the experiment preset.',
  loading: 'Reading the setting…',
  error: 'Could not save, try again',
  restartPending: 'Pending changes — restart the app to apply',
}

const ZH: Record<string, string> = {
  title: '内置浏览器（实验性）',
  description:
    '让 Agent 通过无头 Chromium 浏览网页：导航、读取页面快照、点击、输入、截图。需要本机安装 Chrome、Chromium 或 Edge。experiment 预设默认开启。',
  loading: '正在读取设置…',
  error: '保存失败，请重试',
  restartPending: '有待生效的更改——重启应用后生效',
}

// The vendored DeveloperToolsRow's layout (its CSS module), under a cds- prefix.
const CSS = `
.cds-bs-row { display: flex; align-items: center; justify-content: space-between; gap: 24px; padding: 16px 0; border-bottom: 0.5px solid var(--dsw-alias-border-l2); }
.cds-bs-title { font-size: 14px; line-height: 20px; }
.cds-bs-description { margin-top: 4px; color: var(--dsw-alias-label-secondary); font-size: 12px; line-height: 18px; }
.cds-bs-note { margin-top: 4px; color: var(--dsw-alias-label-warning, #9a6b00); font-size: 12px; line-height: 18px; }
.cds-bs-error { margin-top: 4px; color: var(--dsw-alias-label-danger, #d5484f); font-size: 12px; line-height: 18px; }
`

function installStyles(): void {
  if (document.querySelector('style[data-codesmith-browser-setting]') !== null) return
  const style = document.createElement('style')
  style.dataset.codesmithBrowserSetting = 'true'
  style.textContent = CSS
  document.head.appendChild(style)
}

/** The flag's effective state as the snapshot reports it. */
function flagOf(snapshot: Snapshot): { enabled: boolean; source: string } {
  const entry = snapshot.keys.find(key => key.path === KEY)
  const enabled = entry?.value === true || (entry?.value == null && entry?.default === true)
  return { enabled, source: entry?.source ?? 'default' }
}

export function create(load: Load): { inject: string[]; apply: (ctx: PluginContext) => void } {
  return {
    inject: ['slots', 'locale'],
    apply(ctx) {
      const React = load('react') as any
      const { useState, useEffect } = React
      const { Switch } = load('@codesmith/client-ui-primitives') as any
      installStyles()

      const transport = (
        globalThis as { __CODESMITH_TRANSPORT__?: { rpc?: RpcLike } }
      ).__CODESMITH_TRANSPORT__
      const rpc = transport?.rpc
      // Every outcome resolves here (the bridge carrier rejects on a
      // transport failure), so the row's error branch always runs.
      const call = async (endpoint: string, args: unknown): Promise<RpcResult> => {
        if (rpc === undefined) {
          return { ok: false, error: { code: 'offline', message: 'bridge transport unavailable' } }
        }
        try {
          return await rpc.call('unary', endpoint, { args })
        } catch (error) {
          return { ok: false, error: { code: 'gateway/unreachable', message: String(error) } }
        }
      }
      const describe = (): Promise<RpcResult> => call('agentPresets/describe', {})
      const setBrowser = (enabled: boolean): Promise<RpcResult> =>
        call('agentPresets/apply', { ops: [{ op: 'set', path: KEY, value: enabled }] as Op[] })

      const effect = (ctx as { effect?: PluginContext['effect'] }).effect
      const registerLocale = (locale: string, dict: Record<string, string>): void => {
        if (typeof effect === 'function') {
          effect.call(ctx, () => ctx.locale.register(NS, locale, dict), `browser-setting: ${locale}`)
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
      const t = (key: string): string => {
        const text = bound(key)
        return text === key ? (EN[key] ?? key) : text
      }

      function BrowserRow(props: { t?: (key: string) => string }) {
        const text = (key: string): string => props.t?.(key) ?? t(key)
        const [enabled, setEnabled] = useState(false)
        const [loading, setLoading] = useState(true)
        const [busy, setBusy] = useState(false)
        const [failed, setFailed] = useState(false)
        const [pending, setPending] = useState(false)
        useEffect(() => {
          let cancelled = false
          void describe().then(result => {
            if (cancelled) return
            setLoading(false)
            if (result.ok && result.value !== undefined) {
              const snapshot = result.value as Snapshot
              setEnabled(flagOf(snapshot).enabled)
              setPending(snapshot.restartPending)
            } else {
              setFailed(true)
            }
          })
          return () => {
            cancelled = true
          }
        }, [])
        const onChange = (next: boolean): void => {
          setFailed(false)
          setBusy(true)
          void setBrowser(next)
            .then(result => {
              if (result.ok && result.value !== undefined) {
                setEnabled(flagOf(result.value as Snapshot).enabled)
                setPending(true)
              } else {
                setFailed(true)
              }
            })
            .catch(() => {
              setFailed(true)
            })
            .finally(() => {
              setBusy(false)
            })
        }
        return React.createElement(
          'div',
          { className: 'cds-bs-row' },
          React.createElement(
            'div',
            null,
            React.createElement('div', { className: 'cds-bs-title' }, text('title')),
            React.createElement('div', { className: 'cds-bs-description' }, text('description')),
            loading ? React.createElement('div', { className: 'cds-bs-description' }, text('loading')) : null,
            failed
              ? React.createElement('div', { className: 'cds-bs-error', role: 'alert' }, text('error'))
              : null,
            pending && !failed
              ? React.createElement('div', { className: 'cds-bs-note' }, text('restartPending'))
              : null,
          ),
          React.createElement(Switch, {
            checked: enabled,
            disabled: busy || loading,
            label: text('title'),
            onChange,
          }),
        )
      }

      ctx.slots.inject(
        'settings.general.item',
        () =>
          ctx.slots.register(
            { name: 'settings.general.item', id: 'browser', order: 16, locale: NS },
            BrowserRow,
          ),
      )
    },
  }
}
