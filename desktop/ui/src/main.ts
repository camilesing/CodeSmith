/**
 * CodeSmith Desktop entry: install the transport globals the vendored client
 * expects, then run the stock AppWebEntry boot (module loader from the
 * bootstrap script in index.html, boot graph, activation audit, mount).
 */
import { AppWebEntry } from '@codesmith/client-web'
import * as brandModule from './brand-plugin'
import { buildBootGraph } from './boot-graph.generated'
import { create as createPresetCenter } from './preset-center-plugin'
import { create as createBrowserSetting } from './browser-setting-plugin'
import { create as createWorkspacePreferences } from './workspace-preferences-plugin'
import { create as createSubagentCatalog } from './subagent-catalog-plugin'
import { create as createTicketBoard } from './ticket-board-plugin'
import { create as createOverview } from './overview-plugin'
import { bridgeUrl, initTransport, installApiRouteRedirect } from './transport'
import './shell.css'

// The workspace version baked by vite.config.ts (declared for tsc; the
// define replaces the identifier at build time).
declare const __CODESMITH_CLIENT_VERSION__: string

const g = globalThis as {
  __CODESMITH_BOOT__?: unknown
  __CODESMITH_TRANSPORT__?: unknown
  __CODESMITH_REMOTE_ACCESS__?: unknown
  __CODESMITH_FILE_UPLOAD__?: unknown
  __CODESMITH_CLIENT_VERSION__?: string
}

// The vendored version displays (sidebar brand badge, Settings → General
// current-version row) read this global: their bundles are staged verbatim
// as classic scripts, so a vite define cannot reach them. The value is the
// CLI's own version, keeping the badge in step with `codesmith --version`.
g.__CODESMITH_CLIENT_VERSION__ = __CODESMITH_CLIENT_VERSION__

// Attachment uploads post raw bytes to `api/session/uploadFileBinary` on the
// page origin by default (a background Worker); this page's host lives on
// the bridge origin, so install the vendored file-upload hook that carries
// every upload fetch there instead. It must exist before the client boots —
// the FileUploadRuntime service picks its transport once, at construction.
{
  const bridge = bridgeUrl()
  const hook = g as { __CODESMITH_FILE_UPLOAD__?: { fetch: (input: string | URL, init: RequestInit) => Promise<Response> } }
  hook.__CODESMITH_FILE_UPLOAD__ = {
    fetch: (input, init) => fetch(new URL(String(input), `${bridge}/`), init),
  }
  // The page-relative /api HTTP routes (changes review, present metadata)
  // carry to the bridge origin the same way.
  installApiRouteRedirect(bridge)
}

// Dev affordance for the pixel baseline: `?theme=dark|light` pins the color
// scheme before the vendored theme plugin boots (its dark palette rides
// `prefers-color-scheme` media queries, which a page cannot switch at will).
// No query leaves the real media state alone — the app follows the system.
{
  const requested = new URLSearchParams(globalThis.location?.search).get('theme')
  if (requested === 'dark' || requested === 'light') {
    const nativeMatchMedia = globalThis.matchMedia.bind(globalThis)
    globalThis.matchMedia = (query: string): MediaQueryList =>
      nativeMatchMedia(
        query.replace(/\(prefers-color-scheme:\s*(?:dark|light)\)/g, `(prefers-color-scheme: ${requested})`),
      )
  }
}

// `__TAURI__` is the Tauri global API (`app.withGlobalTauri`); the browser
// preview runs without the shell and skips both native-chrome syncs below.
type TauriInvoke = (cmd: string, args?: Record<string, unknown>) => Promise<unknown>
const invoke = (globalThis as { __TAURI__?: { core?: { invoke?: TauriInvoke } } }).__TAURI__?.core?.invoke

// Native window chrome follows the app theme: the vendored theme presenter
// writes the resolved scheme to `html[data-ds-theme-source]` (`light`, `dark`,
// or `system`). That drives the CSS palette, but the macOS title bar follows the
// window's NSAppearance and stays at the OS scheme until the shell overrides
// it — a dark UI under a light OS showed a white title bar. Forward every
// change; `system` clears the override so the bar follows macOS again.
{
  const sourceAttribute = 'data-ds-theme-source'
  let sent: string | null = null
  const syncNativeTheme = (): void => {
    if (invoke === undefined) return
    const source = document.documentElement.getAttribute(sourceAttribute)
    if (source === sent) return
    sent = source
    const theme = source === 'dark' || source === 'light' ? source : null
    void invoke('set_window_theme', { theme }).catch((error: unknown) => {
      console.warn('codesmith desktop: native window theme sync failed', error)
    })
  }
  new MutationObserver(syncNativeTheme).observe(document.documentElement, { attributeFilter: [sourceAttribute] })
  syncNativeTheme()
}

// The title bar's color follows the page. The shell's title bar is transparent
// (`titleBarStyle: Transparent` in tauri.conf.json) and shows the window
// background, which the shell paints from this sync: an opaque native title
// bar is AppKit's material and takes no page color, so every theme but the
// system grays showed a seam along the top edge. The presenter publishes the
// computed body background to its own `meta[name="theme-color"]` after every
// palette apply (its hook for the surrounding UI) and retracts the meta on
// dispose; forward that value — `null` once retracted — and report a
// translucent body background rather than guess an opaque match for it.
{
  const selector = 'meta[name="theme-color"]'
  let sent: string | null | undefined
  const opaqueRgb = (value: string): [number, number, number] | null => {
    const match = /^rgba?\(\s*(\d+)[\s,]+(\d+)[\s,]+(\d+)(?:\s*[,/]\s*([\d.]+))?\s*\)$/.exec(value)
    if (match === null) return null
    const alpha = match[4] === undefined ? 1 : Number(match[4])
    return alpha === 1 ? [Number(match[1]), Number(match[2]), Number(match[3])] : null
  }
  const syncNativeBackground = (): void => {
    if (invoke === undefined) return
    const content = document.head.querySelector<HTMLMetaElement>(selector)?.content ?? null
    if (content === sent) return
    sent = content
    const rgb = content === null ? null : opaqueRgb(content)
    if (content !== null && rgb === null) {
      console.warn('codesmith desktop: theme-color is not an opaque rgb() color; the title bar keeps its color', content)
      return
    }
    void invoke('set_window_background', { rgb }).catch((error: unknown) => {
      console.warn('codesmith desktop: native window background sync failed', error)
    })
  }
  new MutationObserver(syncNativeBackground).observe(document.head, {
    childList: true, subtree: true, attributes: true, attributeFilter: ['content'],
  })
  syncNativeBackground()
}

// First-party plugin rows ride the module queue: the graph lists them, the
// factory is our statically imported namespace (never fetched over a URL).
// The first-party header actions (ticket board, subagent catalog) borrow the
// client's own React and primitives through the loader's `load` function, so
// their hooks share the client's React instance.
{
  const loader = g as {
    __ModuleLoader__?: {
      load: (r: { id: string; factory: (load?: (spec: string) => unknown) => unknown }) => void
    }
  }
  loader.__ModuleLoader__?.load?.({ id: '@codesmith/desktop-brand', factory: () => brandModule })
  loader.__ModuleLoader__?.load?.({
    id: '@codesmith/desktop-ticket-board',
    factory: load => createTicketBoard(load ?? (() => {
      throw new Error('codesmith desktop: ticket board requires the client module table')
    })),
  })
  loader.__ModuleLoader__?.load?.({
    id: '@codesmith/desktop-subagent-catalog',
    factory: load => createSubagentCatalog(load ?? (() => {
      throw new Error('codesmith desktop: subagent catalog requires the client module table')
    })),
  })
  loader.__ModuleLoader__?.load?.({
    id: '@codesmith/desktop-preset-center',
    factory: load => createPresetCenter(load ?? (() => {
      throw new Error('codesmith desktop: preset center requires the client module table')
    })),
  })
  loader.__ModuleLoader__?.load?.({
    id: '@codesmith/desktop-browser-setting',
    factory: load => createBrowserSetting(load ?? (() => {
      throw new Error('codesmith desktop: the browser setting requires the client module table')
    })),
  })
  loader.__ModuleLoader__?.load?.({
    id: '@codesmith/desktop-workspace-preferences',
    factory: load => createWorkspacePreferences(load ?? (() => {
      throw new Error('codesmith desktop: workspace preferences require the client module table')
    })),
  })
  loader.__ModuleLoader__?.load?.({
    id: '@codesmith/desktop-overview',
    factory: load => createOverview(load ?? (() => {
      throw new Error('codesmith desktop: global overview requires the client module table')
    })),
  })
}

// The boot graph the loader reads in AppWebEntry.run().
g.__CODESMITH_BOOT__ = buildBootGraph()

// The `??<id>/client.js&rev=` URL form cannot be served by a static server
// (the first `?` starts the query string), so bundles are staged under plain
// `<id>/` paths and this hook rewrites loader URLs onto them. AppWebEntry
// adopts a transport-provided loadBundle automatically.
const resolveBundleUrl = (url: string): string => {
  const marker = '/??'
  const at = url.indexOf(marker)
  if (at >= 0) {
    return `${url.slice(0, at + 1)}${url.slice(at + marker.length).replace(/&rev=[^&]*/, '')}`
  }
  return url.includes('&rev=') ? url.replace(/&rev=[^&]*/, '') : url
}
const loadBundle = (url: string): Promise<void> =>
  new Promise((resolve, reject) => {
    const el = document.createElement('script')
    el.async = true
    el.src = resolveBundleUrl(url)
    el.addEventListener('load', () => { el.remove(); resolve() }, { once: true })
    el.addEventListener('error', () => { el.remove(); reject(new Error(`codesmith desktop: bundle ${url} failed to load`)) }, { once: true })
    document.head.append(el)
  })

// Access baseline: without it every permission check answers false.
g.__CODESMITH_REMOTE_ACCESS__ = { type: 'baseline', owner: true }

const container = document.querySelector<HTMLElement>('#root')
if (container === null) throw new Error('codesmith desktop: #root mount point missing')
initTransport().then(carrier => {
  // Carrier-only transport swap: `rpc` replaces the HTTP unary caller and,
  // without `open`, leaves streams to the vendored WebSocket mux at
  // `streamBaseUrl`; `ownsHost` marks the loopback so the connection reports
  // isLoopback (tauri://localhost on Windows would not qualify by hostname
  // alone).
  g.__CODESMITH_TRANSPORT__ = { ownsHost: true, loadBundle, ...carrier }
  new AppWebEntry(container).run(reason => {
    console.error('codesmith desktop: boot failed', reason)
    const report = document.createElement('pre')
    report.style.cssText = 'position:fixed;inset:auto 12px 12px 12px;z-index:9999;margin:0;padding:12px;background:#2b1d1d;color:#ff9c9c;font:12px/1.5 monospace;white-space:pre-wrap;border-radius:8px'
    report.textContent = `codesmith desktop: boot failed\n${reason instanceof Error ? `${reason.message}\n${reason.stack ?? ''}` : String(reason)}`
    document.body.append(report)
  })
})
