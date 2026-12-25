/**
 * Global overview: the sidebar's「全局概览 · Overview」main panel, placed
 * between the Workspace browser and the Automations panel.
 *
 * Every top-level session, by what it is waiting on right now: 待介入 (a
 * pending approval, plan review or question the user must answer, or a turn
 * that stopped on an error the user must retry or abandon), 运行中 (an agent
 * still working), 已结束 (everything else that has ever run, listed for three
 * days after its last run). A row opens its conversation through
 * `uiWorkspace.openSession` — the same navigation the Workspace browser's rows
 * use — and an ended row's「…」menu offers「不再呈现」: the row leaves the overview
 * until the session runs again.
 *
 * The client already derives the facts this reads, so the page issues no RPC
 * of its own: `sessions.list` is the catalog and `uiSession.sessionStatus`
 * carries each session's running flag and pending interaction — the source the
 * Workspace rows' status dots read. The error stop is the bridge's
 * `api-session/error` relay (the client's own `lastAgentError` inlet): the
 * page keeps the failed ids in memory — the Session object's copy dies with
 * its binding, which navigating away releases — and drops one observed running
 * again. Dismissals record the row's `updatedAt`
 * watermark in localStorage (`cds.overview.dismissed.v1`, through
 * client-store's persist): a dismissed session observed running or awaiting
 * input again drops its record while the app is open, and one that ran while
 * the app was closed returns on its own because its watermark moved. Blank
 * (never-run), archived and subagent child sessions are not listed — the
 * first has nothing to show, the other two have their own surfaces.
 *
 * A static module loaded through the vendored module table: `create` receives
 * the loader's `load`, so React, the primitives and the client store are the
 * client's own instances rather than a second bundle.
 */

type Load = (spec: string) => unknown

type Translate = (key: string, params?: Record<string, string | number>) => string

interface SlotsService {
  inject: (slot: string, register: () => unknown) => unknown
  register: (definition: Record<string, unknown>, component: (props: any) => unknown) => unknown
}

interface LocaleService {
  register: (ns: string, locale: string, dict: Record<string, string>) => unknown
  bind?: (ns: string) => Translate
}

interface Observable<T> {
  getSnapshot: () => T
  subscribe: (listener: () => void) => () => void
}

/** One catalog row (`api-session-controller` SessionSummary, the fields this page reads). */
interface SessionRow {
  id: string
  title?: string
  cwd?: string
  parentId?: string
  origin?: 'subagent'
  blank: boolean
  running: boolean
  updatedAt: number
}

interface SessionListSnapshot {
  ids: string[]
  byId: Record<string, SessionRow | undefined>
  /** `pending` until the first Host list arrives; `ready` once the catalog is authoritative. */
  phase: 'pending' | 'ready'
}

interface SessionStatus {
  running: boolean | undefined
  pendingInteraction: { kind: string } | undefined
  completionUnread: boolean
}

interface SessionsService {
  list: Observable<SessionListSnapshot>
}

interface UiSessionService {
  sessionStatus: Observable<ReadonlyMap<string, SessionStatus>>
}

interface UiWorkspaceService {
  openSession: (target: string) => void
}

interface WorkspaceItem {
  path: string
  title: string
  /** Sessions the Workspace accounts for — the sidebar's own grouping key. */
  sessionIds: readonly string[]
}

interface WorkspacesService {
  list: Observable<{ items: readonly WorkspaceItem[]; archivedSessionIds: readonly string[] }>
}

interface RemoteService {
  /** The client's remote event bus; `$on` returns the listener's disposer. */
  $on: (event: string, listener: (...args: any[]) => void) => () => void
}

interface PluginContext {
  slots: SlotsService
  locale: LocaleService
  sessions: SessionsService
  uiSession: UiSessionService
  uiWorkspace: UiWorkspaceService
  workspaces: WorkspacesService
  remote: RemoteService
  effect?: (start: () => unknown, label: string) => unknown
}

type PendingKind = 'approval' | 'plan-review' | 'question'
type Group = 'pending' | 'running' | 'ended'

interface Card {
  id: string
  title: string
  workspace: string
  updatedAt: number
  pendingKind: PendingKind | undefined
  /** The failure text the bridge relayed for a turn that stopped on an error; such a row waits under 待介入 until the session runs again. */
  error: string | undefined
  /** A stop the user has not looked at yet; reads as done rather than idle (the sidebar rows' own rule). */
  completionUnread: boolean
}

interface PageProps {
  t?: Translate
}

interface IconProps {
  size: number
}

const NS = 'codesmith-overview'
const PANEL_ID = 'overview'
const DISMISSED_KEY = 'cds.overview.dismissed.v1'

/** How long after its last run an ended session stays listed (three days). */
const ENDED_WINDOW_MS = 3 * 24 * 60 * 60 * 1000

/** The pending-interaction kinds the sidebar rows surface; anything else is not user-facing. */
const PENDING_KINDS: ReadonlySet<string> = new Set<PendingKind>(['approval', 'plan-review', 'question'])

const EN: Record<string, string> = {
  panel: 'Overview',
  title: 'Overview',
  summary: '{pending} awaiting · {running} running · {ended} ended',
  loading: 'Loading sessions…',
  'group.pending': 'Awaiting you',
  'group.running': 'Running',
  'group.ended': 'Ended',
  'group.pending.hint': 'The agent asked something, or the turn stopped on an error; open the session to answer or retry.',
  'group.running.hint': 'Agents still working.',
  'group.ended.hint': 'Sessions that ended in the last 3 days.「…」hides a session until it runs again.',
  'empty.pending': 'Nothing is waiting for you',
  'empty.running': 'No session is running',
  'empty.ended': 'No ended sessions in the last 3 days',
  'pending.approval': 'Waiting for approval',
  'pending.plan-review': 'Plan awaiting review',
  'pending.question': 'Waiting for answer',
  'pending.error': 'Stopped on error',
  'status.running': 'Running',
  'status.ended': 'Ended',
  untitled: 'Untitled session',
  noWorkspace: 'No workspace',
  'row.open': 'Open session: {title}',
  'row.more': 'Actions for {title}',
  dismiss: 'Hide until it runs again',
  'time.now': 'now',
  'time.minutes': '{n}min',
  'time.hours': '{n}h',
  'time.days': '{n}d',
  'time.months': '{n}mo',
  'time.years': '{n}y',
  'time.ago': '{t} ago',
}

const ZH: Record<string, string> = {
  panel: '全局概览',
  title: '全局概览',
  summary: '待介入 {pending} · 运行中 {running} · 已结束 {ended}',
  loading: '正在加载会话…',
  'group.pending': '待介入',
  'group.running': '运行中',
  'group.ended': '已结束',
  'group.pending.hint': 'agent 在等待你的介入，打开会话即可处理。',
  'group.running.hint': '仍在持续工作的会话。',
  'group.ended.hint': '近 3 天内结束的会话，可通过「…」操作不再呈现，直到再次运行才会回来。',
  'empty.pending': '没有待介入的会话',
  'empty.running': '没有运行中的会话',
  'empty.ended': '近 3 天没有已结束的会话',
  'pending.approval': '等待审批',
  'pending.plan-review': '计划待审',
  'pending.question': '等待回答',
  'pending.error': '出错停止',
  'status.running': '运行中',
  'status.ended': '已结束',
  untitled: '未命名会话',
  noWorkspace: '无工作区',
  'row.open': '打开会话：{title}',
  'row.more': '{title} 的操作',
  dismiss: '不再呈现',
  'time.now': '刚刚',
  'time.minutes': '{n}分钟',
  'time.hours': '{n}小时',
  'time.days': '{n}天',
  'time.months': '{n}个月',
  'time.years': '{n}年',
  'time.ago': '{t}前',
}

const CSS = `
.cds-ov-page {
  display: flex; width: 100%; height: 100%; min-width: 0; min-height: 0;
  overflow: hidden;
  color: var(--dsw-alias-label-primary);
  background: var(--dsw-alias-bg-base);
  font-size: 14px; line-height: 1.6;
}
/* The Automations page's scroll column: the content column takes the whole
   viewport so the centered board reaches the scrollbar. */
.cds-ov-scroll {
  flex: 1; min-height: 0; overflow: auto; scrollbar-gutter: stable;
  --cds-scrollbar-width: 9px;
  --cds-scrollbar-thumb-border: 2px;
}
.cds-ov-content {
  max-width: 1180px; margin: 0 auto;
  padding: 0 clamp(24px, 4vw, 48px) 48px;
}
.cds-ov-heading {
  display: flex; flex-direction: column; gap: 4px;
  /* The heading starts at the window's top edge; the strip above it is the
     row's own box (the Automations page's 28px inset, plus the frame's top
     clearance under the macOS hiddenInset titlebar). */
  padding-top: 28px; margin-bottom: 20px;
}
[data-platform='darwin'] .cds-ov-heading {
  padding-top: calc(28px + var(--cds-frame-top-clearance, 0px));
}
.cds-ov-heading h1 {
  margin: 0; font-size: 20px; line-height: 28px; font-weight: 500;
  /* A programmatic focus target only (focus returns here after a dismissed
     row takes its menu's anchor away); not an interactive control. */
  outline: none;
}
.cds-ov-summary {
  margin: 0; color: var(--dsw-alias-label-tertiary);
  font-size: 13px; line-height: 20px;
}
/* Three status columns on a wide frame; stacked once the center cannot
   hold three readable columns (the right panel open, a narrow window). */
.cds-ov-board {
  display: grid; grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 16px; align-items: start;
}
@media (max-width: 1100px) {
  .cds-ov-board { grid-template-columns: minmax(0, 1fr); }
}
.cds-ov-column { display: flex; flex-direction: column; gap: 8px; min-width: 0; }
.cds-ov-column-head { display: flex; align-items: center; gap: 8px; min-height: 28px; }
.cds-ov-column-head h2 {
  margin: 0; font-size: 14px; line-height: 22px; font-weight: 500;
  color: var(--dsw-alias-label-primary);
}
.cds-ov-count {
  display: inline-flex; align-items: center; justify-content: center;
  min-width: 20px; height: 20px; padding: 0 6px; border-radius: 10px;
  background: var(--dsw-alias-fill-l1); color: var(--dsw-alias-label-secondary);
  font-size: 11px; line-height: 20px; font-variant-numeric: tabular-nums;
}
.cds-ov-hint {
  margin: 0; color: var(--dsw-alias-label-tertiary);
  font-size: 12px; line-height: 18px;
}
.cds-ov-list {
  list-style: none; margin: 0; padding: 0;
  display: flex; flex-direction: column; gap: 6px;
}
.cds-ov-card {
  display: flex; align-items: stretch;
  border: 0.5px solid var(--dsw-alias-border-l3);
  border-radius: var(--dsw-radius-lg);
  background: var(--dsw-alias-bg-layer-1);
}
.cds-ov-card-main {
  display: flex; flex: 1; min-width: 0; align-items: flex-start; gap: 10px;
  padding: 10px 12px; border: 0; border-radius: var(--dsw-radius-lg);
  background: transparent; color: inherit; text-align: left;
  font: inherit; cursor: pointer;
}
.cds-ov-card-main:focus-visible { background: var(--dsw-alias-fill-l1); }
@media (hover: hover) {
  .cds-ov-card-main:hover { background: var(--dsw-alias-interactive-bg-hover); }
}
.cds-ov-dot { flex: none; margin-top: 5px; }
.cds-ov-card-body { display: flex; flex: 1; flex-direction: column; gap: 2px; min-width: 0; }
.cds-ov-card-title {
  color: var(--dsw-alias-label-primary); font-size: 13px; line-height: 20px;
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
}
.cds-ov-card-meta {
  color: var(--dsw-alias-label-tertiary); font-size: 12px; line-height: 18px;
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
}
.cds-ov-more-anchor { flex: none; display: inline-flex; }
.cds-ov-more {
  display: inline-flex; align-items: center; justify-content: center;
  width: 28px; height: 28px; margin: 4px 4px 4px 0; padding: 0; border: 0;
  border-radius: var(--dsw-radius-sm); background: transparent;
  color: var(--dsw-alias-label-tertiary); cursor: pointer;
}
.cds-ov-more:focus-visible { color: var(--dsw-alias-label-secondary); background: var(--dsw-alias-interactive-bg-hover); }
@media (hover: hover) {
  .cds-ov-more:hover { color: var(--dsw-alias-label-secondary); background: var(--dsw-alias-interactive-bg-hover); }
}
.cds-ov-empty {
  margin: 0; padding: 12px;
  border: 0.5px dashed var(--dsw-alias-border-l3); border-radius: var(--dsw-radius-lg);
  color: var(--dsw-alias-label-tertiary); font-size: 12px; line-height: 18px;
}
.cds-ov-loading {
  margin: 0; padding: 12px 0;
  color: var(--dsw-alias-label-tertiary); font-size: 12px; line-height: 18px;
}
`

function installStyles(): void {
  if (document.querySelector('style[data-codesmith-overview]') !== null) return
  const style = document.createElement('style')
  style.dataset.codesmithOverview = 'true'
  style.textContent = CSS
  document.head.appendChild(style)
}

/** The pending kind a row surfaces, or undefined when nothing user-facing is pending. */
function pendingKindOf(status: SessionStatus | undefined): PendingKind | undefined {
  const kind = status?.pendingInteraction?.kind
  return kind !== undefined && PENDING_KINDS.has(kind) ? (kind as PendingKind) : undefined
}

/** Whether a session counts as alive: running, or waiting on the user. */
function isAlive(status: SessionStatus | undefined): boolean {
  return status?.running === true || pendingKindOf(status) !== undefined
}

function basename(path: string): string {
  const parts = path.replace(/[\\/]+$/, '').split(/[\\/]/)
  return parts[parts.length - 1] || path
}

/** Create the plugin body with the loader's shared module table. */
export function create(load: Load): { inject: string[]; apply: (ctx: PluginContext) => void } {
  return {
    inject: ['slots', 'locale', 'sessions', 'uiSession', 'uiWorkspace', 'workspaces', 'remote'],
    apply(ctx) {
      const React = load('react') as any
      const { useSyncExternalStore } = React
      const primitives = load('@codesmith/client-ui-primitives') as any
      const {
        Menu,
        MenuItemButton,
        StateDot,
        IconEllipsisOutlineRegular,
        IconLayersOutlineRegular,
        relativeTime,
      } = primitives
      const createSnapshotStore = (load('@codesmith/client-store') as any).createSnapshotStore as
        <T>(init: T, opts?: { persist?: { name: string } }) => {
          getSnapshot: () => T
          subscribe: (listener: () => void) => () => void
          set: (next: T) => void
        }

      installStyles()

      const effect = (ctx as { effect?: PluginContext['effect'] }).effect
      const attach = (start: () => () => void, label: string): void => {
        if (typeof effect === 'function') effect.call(ctx, start, label)
        else start()
      }

      // --- copy ---
      const interpolate = (text: string, params?: Record<string, string | number>): string =>
        params === undefined ? text : text.replace(/\{(\w+)\}/g, (match, name: string) => {
          const value = params[name]
          return value === undefined ? match : String(value)
        })
      const english: Translate = (key, params) => interpolate(EN[key] ?? key, params)
      const registerLocale = (locale: string, dict: Record<string, string>): void => {
        if (typeof effect === 'function') {
          effect.call(ctx, () => ctx.locale.register(NS, locale, dict), `overview: ${locale}`)
        } else {
          ctx.locale.register(NS, locale, dict)
        }
      }
      registerLocale('en', EN)
      registerLocale('zh', ZH)
      const bound = typeof ctx.locale.bind === 'function' ? ctx.locale.bind(NS) : (key: string) => key
      const translate: Translate = (key, params) => {
        const text = bound(key, params)
        return text === key ? english(key, params) : text
      }

      // ---「不再呈现」records: session id → the row's `updatedAt` when dismissed ---
      const dismissed = createSnapshotStore<Record<string, number>>({}, { persist: { name: DISMISSED_KEY } })
      // --- error stops: session id → the failure text the bridge relayed, this app run only ---
      // Not persisted: a restart forgets it, like `completionUnread`. The page
      // keeps its own copy because the object layer's `lastAgentError` dies
      // with the Session binding, which navigating away releases; a mark leaves
      // once the session runs again.
      const failures = createSnapshotStore<Record<string, string>>({})
      /**
       * Drop the records that no longer apply. A dismissed session that is
       * running or awaiting input again re-enters the overview (and its next
       * ending is a fresh ended row); a record whose session left the ready
       * catalog is stale. An error mark leaves the same two ways except that
       * awaiting input does not clear it — only a new run does. The phase gate
       * keeps an empty pre-list from wiping every record at boot.
       */
      const prune = <T>(store: {
        getSnapshot: () => Record<string, T>
        set: (next: Record<string, T>) => void
      }, drop: (id: string) => boolean): void => {
        const records = store.getSnapshot()
        const stale = Object.keys(records).filter(drop)
        if (stale.length === 0) return
        const next = { ...records }
        for (const id of stale) delete next[id]
        store.set(next)
      }
      const reconcile = (): void => {
        const list = ctx.sessions.list.getSnapshot()
        const statuses = ctx.uiSession.sessionStatus.getSnapshot()
        const gone = (id: string): boolean => list.phase === 'ready' && list.byId[id] === undefined
        prune(dismissed, id => isAlive(statuses.get(id)) || gone(id))
        prune(failures, id => statuses.get(id)?.running === true || gone(id))
      }
      attach(() => ctx.sessions.list.subscribe(reconcile), 'overview: record reconcile (list)')
      attach(() => ctx.uiSession.sessionStatus.subscribe(reconcile), 'overview: record reconcile (status)')
      reconcile()
      attach(() => ctx.remote.$on('api-session/error', (sessionId: string, message: unknown) => {
        failures.set({ ...failures.getSnapshot(), [sessionId]: typeof message === 'string' ? message : '' })
      }), 'overview: error stops (api-session/error)')

      // --- derivation ---
      function useSource<T>(source: Observable<T>): T {
        // The vendored services expose class methods; `useSyncExternalStore`
        // calls what it is handed as bare functions, so bind both once per
        // source (a new `subscribe` identity would re-subscribe every render).
        const boundSource = React.useMemo(() => ({
          subscribe: (listener: () => void) => source.subscribe(listener),
          getSnapshot: () => source.getSnapshot(),
        }), [source])
        return useSyncExternalStore(boundSource.subscribe, boundSource.getSnapshot, boundSource.getSnapshot)
      }

      /** A minute clock so relative times stay true while the page is open. */
      function useClock(): number {
        const [now, setNow] = React.useState(() => Date.now())
        React.useEffect(() => {
          const timer = window.setInterval(() => { setNow(Date.now()) }, 60_000)
          return () => { window.clearInterval(timer) }
        }, [])
        return now
      }

      function relativeLabel(at: number, now: number, t: Translate): string {
        const { unit, n } = relativeTime(at, now)
        if (unit === 'now') return t('time.now')
        return t('time.ago', { t: t(`time.${unit}`, { n }) })
      }

      interface Derived {
        pending: Card[]
        running: Card[]
        ended: Card[]
      }

      function derive(t: Translate, now: number): Derived {
        const list = ctx.sessions.list.getSnapshot()
        const statuses = ctx.uiSession.sessionStatus.getSnapshot()
        const workspaces = ctx.workspaces.list.getSnapshot()
        const records = dismissed.getSnapshot()
        const marks = failures.getSnapshot()
        const archived = new Set(workspaces.archivedSessionIds)
        const titles = new Map(workspaces.items.map(item => [item.path, item.title]))
        // Session membership is the sidebar's grouping key; a session created
        // in a Workspace reaches the client first as a placeholder without
        // `cwd`, so `cwd` alone would file it as 「无工作区」 here while its
        // sidebar row sits in the Workspace.
        const owners = new Map<string, WorkspaceItem>()
        for (const item of workspaces.items) {
          for (const sessionId of item.sessionIds) owners.set(sessionId, item)
        }
        const groups: Derived = { pending: [], running: [], ended: [] }
        for (const id of list.ids) {
          const row = list.byId[id]
          // Child sessions have their own catalog; a blank has never run; an
          // archived session was put away by the user.
          if (row === undefined || row.origin === 'subagent' || row.parentId !== undefined
            || row.blank || archived.has(id)) continue
          const status = statuses.get(id)
          const pendingKind = pendingKindOf(status)
          // A pending interaction outranks a relayed error on the row; the
          // mark itself waits for the next run like any other.
          const error = pendingKind === undefined ? marks[id] : undefined
          const owner = owners.get(id)
          const card: Card = {
            id,
            title: row.title?.trim() || t('untitled'),
            workspace: owner !== undefined
              ? owner.title
              : row.cwd === undefined || row.cwd === ''
                ? t('noWorkspace')
                : (titles.get(row.cwd) ?? basename(row.cwd)),
            updatedAt: row.updatedAt,
            pendingKind,
            error,
            completionUnread: status?.completionUnread === true,
          }
          if (pendingKind !== undefined || error !== undefined) groups.pending.push(card)
          else if ((status?.running ?? row.running) === true) groups.running.push(card)
          else if (records[id] !== row.updatedAt && now - row.updatedAt <= ENDED_WINDOW_MS) groups.ended.push(card)
        }
        const newest = (left: Card, right: Card): number => right.updatedAt - left.updatedAt
        groups.pending.sort(newest)
        groups.running.sort(newest)
        groups.ended.sort(newest)
        return groups
      }

      // --- components ---
      function CardRow({ card, group, t, onDismiss }: { card: Card; group: Group; t: Translate; onDismiss: (card: Card) => void }) {
        const [menuOpen, setMenuOpen] = React.useState(false)
        const now = useClock()
        const state = group === 'pending' ? 'warning' : group === 'running' ? 'ongoing' : card.completionUnread ? 'done' : 'idle'
        const openLabel = t('row.open', { title: card.title })
        const stateLabel = card.pendingKind !== undefined
          ? t(`pending.${card.pendingKind}`)
          : card.error !== undefined ? t('pending.error')
          : group === 'running' ? t('status.running') : t('status.ended')
        const main = React.createElement(
          'button',
          {
            key: 'main',
            type: 'button',
            className: 'cds-ov-card-main',
            // `aria-label` names the button to the exclusion of its contents,
            // so the status word rides the label itself: the dot carries the
            // visual, this carries it to a screen reader.
            'aria-label': `${openLabel} · ${stateLabel}`,
            // A stopped-on-error row carries the relayed text under the
            // title, so the user can tell a retry from an abandon before
            // opening the session.
            title: card.error === undefined || card.error === '' ? card.title : `${card.title}\n${card.error}`,
            onClick: () => { ctx.uiWorkspace.openSession(card.id) },
          },
          React.createElement(StateDot, { state, size: 10, className: 'cds-ov-dot' }),
          React.createElement(
            'span',
            { className: 'cds-ov-card-body' },
            React.createElement('span', { className: 'cds-ov-card-title' }, card.title),
            React.createElement('span', { className: 'cds-ov-card-meta' }, `${card.workspace} · ${relativeLabel(card.updatedAt, now, t)}`),
          ),
        )
        if (group !== 'ended') return React.createElement('div', { className: 'cds-ov-card' }, main)
        const dismiss = (): void => {
          setMenuOpen(false)
          onDismiss(card)
        }
        const more = React.createElement(
          Menu,
          {
            open: menuOpen,
            onClose: () => { setMenuOpen(false) },
            portal: true,
            autoFocus: true,
            align: 'end',
            side: 'bottom',
            className: 'cds-ov-more-anchor',
            anchor: React.createElement(
              'button',
              {
                type: 'button',
                className: 'cds-ov-more',
                'aria-label': t('row.more', { title: card.title }),
                'aria-haspopup': 'menu',
                'aria-expanded': menuOpen,
                onClick: () => { setMenuOpen((value: boolean) => !value) },
              },
              React.createElement(IconEllipsisOutlineRegular, { size: 16 }),
            ),
          },
          React.createElement(MenuItemButton, { onSelect: dismiss }, t('dismiss')),
        )
        return React.createElement('div', { className: 'cds-ov-card' }, main, more)
      }

      function Column({ group, cards, t, onDismiss }: { group: Group; cards: Card[]; t: Translate; onDismiss: (card: Card) => void }) {
        return React.createElement(
          'section',
          { className: 'cds-ov-column', 'aria-label': t(`group.${group}`) },
          React.createElement(
            'header',
            { className: 'cds-ov-column-head' },
            React.createElement('h2', null, t(`group.${group}`)),
            React.createElement('span', { className: 'cds-ov-count' }, cards.length),
          ),
          React.createElement('p', { className: 'cds-ov-hint' }, t(`group.${group}.hint`)),
          cards.length === 0
            ? React.createElement('p', { className: 'cds-ov-empty' }, t(`empty.${group}`))
            : React.createElement(
              'ul',
              { className: 'cds-ov-list' },
              cards.map(card => React.createElement(
                'li',
                { key: card.id },
                React.createElement(CardRow, { card, group, t, onDismiss }),
              )),
            ),
        )
      }

      function OverviewPage(props: PageProps) {
        const t: Translate = typeof props.t === 'function' ? props.t : translate
        // Subscribe to the three sources the derivation reads; the snapshots
        // are read fresh inside the memo so one derivation covers all of them.
        useSource(ctx.sessions.list)
        useSource(ctx.uiSession.sessionStatus)
        useSource(ctx.workspaces.list)
        useSource(dismissed)
        useSource(failures)
        const phase = ctx.sessions.list.getSnapshot().phase
        // The minute clock keeps the ended column's three-day window true
        // while the page is open, the same way it keeps the row times true.
        const now = useClock()
        const groups = React.useMemo(() => derive(t, now), [t, phase, now,
          ctx.sessions.list.getSnapshot(), ctx.uiSession.sessionStatus.getSnapshot(),
          ctx.workspaces.list.getSnapshot(), dismissed.getSnapshot(), failures.getSnapshot()])
        const headingRef = React.useRef<HTMLHeadingElement>(null)
        const onDismiss = (card: Card): void => {
          const records = dismissed.getSnapshot()
          dismissed.set({ ...records, [card.id]: card.updatedAt })
          // The row's menu returns focus to its anchor, which just unmounted
          // with the row; land on the page heading instead of the document.
          window.requestAnimationFrame(() => {
            if (document.activeElement === document.body || document.activeElement === null) {
              headingRef.current?.focus()
            }
          })
        }
        const columns: readonly [Group, Card[]][] = [
          ['pending', groups.pending],
          ['running', groups.running],
          ['ended', groups.ended],
        ]
        return React.createElement(
          'div',
          { className: 'cds-ov-page' },
          React.createElement(
            'div',
            { className: 'cds-ov-scroll' },
            React.createElement(
              'div',
              { className: 'cds-ov-content' },
              React.createElement(
                'div',
                { className: 'cds-ov-heading' },
                React.createElement('h1', { ref: headingRef, tabIndex: -1 }, t('title')),
                phase === 'ready'
                  ? React.createElement('p', { className: 'cds-ov-summary' }, t('summary', {
                    pending: groups.pending.length,
                    running: groups.running.length,
                    ended: groups.ended.length,
                  }))
                  : null,
              ),
              phase === 'ready'
                ? React.createElement(
                  'div',
                  { className: 'cds-ov-board' },
                  columns.map(([group, cards]) => React.createElement(Column, { key: group, group, cards, t, onDismiss })),
                )
                : React.createElement('p', { className: 'cds-ov-loading' }, t('loading')),
            ),
          ),
        )
      }

      /** Decorative sidebar glyph; the sidebar owns the row's accessible label. */
      function OverviewIcon({ size }: IconProps) {
        return React.createElement(IconLayersOutlineRegular, { size })
      }

      // The main panel body, keyed like the Automations page so the layout's
      // `selectPanel('overview')` swaps it in for the Conversation.
      ctx.slots.inject('main', () => ctx.slots.register(
        { name: 'main', key: PANEL_ID, locale: NS },
        OverviewPage,
      ))
      // The launcher row: `order` 5 sorts it ahead of Automations (10), so it
      // sits between the Workspace browser below the panel list and that row.
      ctx.slots.inject('sidebar.panellist', () => ctx.slots.register(
        { name: 'sidebar.panellist', id: PANEL_ID, order: 5, locale: NS, label: () => translate('panel') },
        OverviewIcon,
      ))
    },
  }
}
