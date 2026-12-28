/**
 * The global overview's derivation, pure: every rule the page applies to the
 * client's snapshots lives here as a function of those snapshots, so the three
 * columns can be checked without a DOM, a module loader or a React instance
 * (`overview-derive.test.ts`, `node --test`). `overview-plugin.ts` wires the
 * stores and renders what `derive` returns.
 */

export type Translate = (key: string, params?: Record<string, string | number>) => string

/** One catalog row (`api-session-controller` SessionSummary, the fields the page reads). */
export interface SessionRow {
  id: string
  title?: string
  cwd?: string
  parentId?: string
  origin?: 'subagent'
  blank: boolean
  running: boolean
  updatedAt: number
}

export interface SessionStatus {
  running: boolean | undefined
  pendingInteraction: { kind: string } | undefined
  completionUnread: boolean
}

export interface WorkspaceItem {
  path: string
  title: string
  /** Sessions the Workspace accounts for — the sidebar's own grouping key. */
  sessionIds: readonly string[]
}

export type PendingKind = 'approval' | 'plan-review' | 'question'
export type Group = 'pending' | 'running' | 'ended'

export interface Card {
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

export interface Derived {
  pending: Card[]
  running: Card[]
  ended: Card[]
}

/** The snapshots one derivation reads. */
export interface DeriveInput {
  list: { ids: readonly string[]; byId: Readonly<Record<string, SessionRow | undefined>> }
  statuses: ReadonlyMap<string, SessionStatus>
  workspaces: { items: readonly WorkspaceItem[]; archivedSessionIds: readonly string[] }
  /** session id → the row's `updatedAt` when the user hid it (localStorage). */
  dismissed: Readonly<Record<string, number>>
  /** session id → the failure text the bridge relayed (page memory, re-seeded by the `$events` replay). */
  failures: Readonly<Record<string, string>>
  now: number
}

/** How long after its last run an ended session stays listed (three days). */
export const ENDED_WINDOW_MS = 3 * 24 * 60 * 60 * 1000

/** The pending-interaction kinds the sidebar rows surface; anything else is not user-facing. */
const PENDING_KINDS: ReadonlySet<string> = new Set<PendingKind>(['approval', 'plan-review', 'question'])

/** The pending kind a row surfaces, or undefined when nothing user-facing is pending. */
export function pendingKindOf(status: SessionStatus | undefined): PendingKind | undefined {
  const kind = status?.pendingInteraction?.kind
  return kind !== undefined && PENDING_KINDS.has(kind) ? (kind as PendingKind) : undefined
}

/** Whether a session counts as alive: running, or waiting on the user. */
export function isAlive(status: SessionStatus | undefined): boolean {
  return status?.running === true || pendingKindOf(status) !== undefined
}

export function basename(path: string): string {
  const parts = path.replace(/[\\/]+$/, '').split(/[\\/]/)
  return parts[parts.length - 1] || path
}

/** Group every listed top-level session under 待介入 / 运行中 / 已结束, newest first. */
export function derive(input: DeriveInput, t: Translate): Derived {
  const { list, statuses, workspaces, dismissed, failures, now } = input
  const archived = new Set(workspaces.archivedSessionIds)
  const titles = new Map(workspaces.items.map(item => [item.path, item.title]))
  // Session membership is the sidebar's grouping key; a session created
  // in a Workspace reaches the client first as a placeholder without
  // `cwd`, so `cwd` alone would file it as 「无工作区」 here while its
  // sidebar row sits in the Workspace (8d4812f9).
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
    const error = pendingKind === undefined ? failures[id] : undefined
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
    // `uiSession.sessionStatus` is the live flag (the `api-session/status`
    // relay moves it); the row's own is the list's snapshot.
    else if ((status?.running ?? row.running) === true) groups.running.push(card)
    else if (dismissed[id] !== row.updatedAt && now - row.updatedAt <= ENDED_WINDOW_MS) groups.ended.push(card)
  }
  const newest = (left: Card, right: Card): number => right.updatedAt - left.updatedAt
  groups.pending.sort(newest)
  groups.running.sort(newest)
  groups.ended.sort(newest)
  return groups
}
