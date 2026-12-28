import test from 'node:test'
import assert from 'node:assert/strict'
import {
  ENDED_WINDOW_MS,
  basename,
  derive,
  isAlive,
  pendingKindOf,
  type DeriveInput,
  type SessionRow,
  type SessionStatus,
} from './overview-derive.ts'

const NOW = 1_800_000_000_000

function row(id: string, overrides: Partial<SessionRow> = {}): SessionRow {
  return { id, blank: false, running: false, updatedAt: NOW - 60_000, cwd: '/w/api', ...overrides }
}

function input(list: SessionRow[], overrides: Partial<DeriveInput> = {}): DeriveInput {
  const byId: Record<string, SessionRow> = {}
  for (const r of list) byId[r.id] = r
  return {
    list: { ids: list.map(r => r.id), byId },
    statuses: new Map(),
    workspaces: { items: [], archivedSessionIds: [] },
    dismissed: {},
    failures: {},
    now: NOW,
    ...overrides,
  }
}

const t = (key: string): string => key

/** Found in the desktop (8d4812f9): a session created in a Workspace reaches
 * the client as a placeholder without `cwd`; filed by `cwd` alone it read
 * 「无工作区」 while its sidebar row sat in the Workspace. */
test('a placeholder row without a cwd files under the Workspace that accounts for it', () => {
  const groups = derive(input([row('s1', { cwd: undefined })], {
    workspaces: { items: [{ path: '/w/api', title: 'Api', sessionIds: ['s1'] }], archivedSessionIds: [] },
  }), t)
  assert.equal(groups.ended[0]?.workspace, 'Api')
})

test('a row with a cwd takes its Workspace title, else the basename; no cwd and no Workspace is 无工作区', () => {
  const titled = derive(input([row('s1', { cwd: '/w/api' })], {
    workspaces: { items: [{ path: '/w/api', title: 'Api', sessionIds: [] }], archivedSessionIds: [] },
  }), t)
  assert.equal(titled.ended[0]?.workspace, 'Api')
  const bare = derive(input([row('s1', { cwd: '/w/other/' })]), t)
  assert.equal(bare.ended[0]?.workspace, 'other')
  const none = derive(input([row('s1', { cwd: undefined })]), t)
  assert.equal(none.ended[0]?.workspace, 'noWorkspace')
})

test('the live sessionStatus flag overrides the list row\'s running', () => {
  const groups = derive(input([row('s1', { running: false }), row('s2', { running: true })], {
    statuses: new Map([
      ['s1', { running: true, pendingInteraction: undefined, completionUnread: false }],
      ['s2', { running: false, pendingInteraction: undefined, completionUnread: false }],
    ]),
  }), t)
  assert.deepEqual(groups.running.map(card => card.id), ['s1'])
  assert.deepEqual(groups.ended.map(card => card.id), ['s2'])
})

test('a pending interaction outranks a relayed error, and an error alone files the row under 待介入', () => {
  const groups = derive(
    input([row('s1'), row('s2')], {
      failures: { s1: 'provider 502', s2: 'quota exhausted' },
      statuses: new Map([
        ['s1', { running: false, pendingInteraction: { kind: 'question' }, completionUnread: false }],
      ]),
    }),
    t,
  )
  assert.deepEqual(groups.pending.map(card => [card.id, card.pendingKind, card.error]), [
    ['s1', 'question', undefined],
    ['s2', undefined, 'quota exhausted'],
  ])
})

test('a dismissal records the row\'s watermark: an unchanged row stays hidden, a row that ran again returns', () => {
  const dismissedAt = NOW - 60_000
  const groups = derive(input([row('s1'), row('s2', { updatedAt: NOW - 30_000 })], { dismissed: { s1: dismissedAt, s2: dismissedAt } }), t)
  assert.deepEqual(groups.ended.map(card => card.id), ['s2'])
})

test('an ended session older than three days leaves the column', () => {
  const groups = derive(input([row('old', { updatedAt: NOW - ENDED_WINDOW_MS - 1 }), row('edge', { updatedAt: NOW - ENDED_WINDOW_MS })]), t)
  assert.deepEqual(groups.ended.map(card => card.id), ['edge'])
})

test('archived, subagent, child and blank rows are not listed', () => {
  const groups = derive(input([
    row('kept'),
    row('archived'),
    row('child', { origin: 'subagent' }),
    row('nested', { parentId: 'p' }),
    row('blank', { blank: true }),
  ], { workspaces: { items: [], archivedSessionIds: ['archived'] } }), t)
  assert.deepEqual(groups.ended.map(card => card.id), ['kept'])
})

test('each column sorts newest first and an untitled row localizes', () => {
  const groups = derive(input([
    row('older', { updatedAt: NOW - 5_000 }),
    row('newer', { updatedAt: NOW - 1_000 }),
    row('untitled', { title: '  ', updatedAt: NOW - 500 }),
  ]), t)
  assert.deepEqual(groups.ended.map(card => card.id), ['untitled', 'newer', 'older'])
  assert.equal(groups.ended[0]?.title, 'untitled')
})

test('pendingKindOf surfaces only the user-facing kinds; isAlive is running or pending', () => {
  const status = (running: boolean, kind?: string): SessionStatus => ({ running, pendingInteraction: kind === undefined ? undefined : { kind }, completionUnread: false })
  assert.equal(pendingKindOf(status(false, 'approval')), 'approval')
  assert.equal(pendingKindOf(status(false, 'tool-review')), undefined)
  assert.equal(pendingKindOf(undefined), undefined)
  assert.equal(isAlive(status(true)), true)
  assert.equal(isAlive(status(false, 'question')), true)
  assert.equal(isAlive(status(false)), false)
})

test('basename strips trailing separators on either style of path', () => {
  assert.equal(basename('/w/api/'), 'api')
  assert.equal(basename('C:\\w\\api\\'), 'api')
  assert.equal(basename('api'), 'api')
})
