import { beforeEach, expect, it, vi } from 'vitest';
import type { SyncIssue, SyncResult } from '$lib/types';
import { runProjectSync } from './sync-run';

const { sync, toast, wait } = vi.hoisted(() => ({ sync: vi.fn(), toast: vi.fn(), wait: vi.fn() }));
vi.mock('$lib/sync-core', () => ({ syncProjectCore: sync, probeSharedCore: vi.fn() }));
vi.mock('$lib/api/tauri-commands', () => ({ waitForRepos: wait }));
vi.mock('$lib/stores/ui', () => ({ addToast: toast }));
vi.mock('$lib/stores/repos', () => ({ isSyncing: { set: vi.fn() } }));
vi.mock('$lib/stores/shared', () => ({ refreshAfterSync: vi.fn() }));
vi.mock('$lib/stores/autosync', () => ({ noteManualSync: vi.fn() }));

const defer: SyncIssue = { code: 'shared_chronology_deferred', subject: 'example/waiting' };
const report = (errors: SyncIssue[], copied = 0): SyncResult => ({
  errors, copied, responses: 0, migrated: 0, auto_closed: [], committed: [], rules_taken: [], rules_lost: [],
  admin_checks: [], busy: [],
});

beforeEach(() => {
  for (const mock of [sync, toast, wait]) mock.mockReset();
});

it('does not report either an error or completed sync for a routine wait', async () => {
  sync.mockResolvedValueOnce(report([defer]));
  await runProjectSync(1);
  expect(toast).not.toHaveBeenCalled();
});

it('reports an actual next step without counting deferred work in the warning', async () => {
  sync.mockResolvedValueOnce(report([
    defer, { code: 'shared_checkout_branch', subject: 'example/repo', target: 'dev' },
  ], 1));
  await runProjectSync(1);
  expect(toast.mock.calls.map(call => call[1])).toEqual(['info', 'warning']);
  const warning = toast.mock.calls[1][0];
  expect(warning).toContain('(1)');
  expect(warning).toContain('dev');
  expect(warning).not.toContain(defer.subject);
});

it('replaces a confirmed access error with steps, not raw Git output', async () => {
  sync.mockRejectedValueOnce('Auth: raw git output');
  expect(await runProjectSync(1)).toBeNull();
  expect(toast).toHaveBeenCalledTimes(1);
  expect(toast.mock.calls[0][1]).toBe('error');
  expect(toast.mock.calls[0][0]).toContain('GitHub');
  expect(toast.mock.calls[0][0]).not.toContain('raw git output');
});

it('reports a typed Git access issue, but not a transient network failure in the same run', async () => {
  sync.mockResolvedValueOnce(report([
    { code: 'shared_fetch_failed', subject: 'example/offline', detail: 'Timeout: git fetch timed out' },
    { code: 'shared_fetch_failed', subject: 'example/private', detail: 'Auth: git fetch failed' },
  ]));
  await runProjectSync(1);
  expect(toast.mock.calls.map(call => call[1])).toEqual(['warning']);
  expect(toast.mock.calls[0][0]).toContain('example/private');
  expect(toast.mock.calls[0][0]).not.toMatch(/example\/offline|git fetch failed/);
});

const held = (copied = 0): SyncResult => ({ ...report([], copied), busy: [{ id: 7, name: 'api' }, { id: 9, name: 'web' }] });
/** Let every settled promise of the detached retry run. */
const settle = () => new Promise((resolve) => setTimeout(resolve));
const texts = () => toast.mock.calls.map(([text, type]) => [type, text]);

it('tells at once why letters are not moving', async () => {
  const holds = [{ repo_id: 7, repo: 'api', code: 'branch', params: ['feature', 'dev'], held_secs: 0 }];
  sync.mockResolvedValueOnce({ ...report([]), holds });
  await runProjectSync(1);
  const [text, type] = toast.mock.calls.at(-1)!;
  expect(type).toBe('warning');
  expect(text).toMatch(/^api: .*feature.*dev/);
});

it('names busy repos once, waits for them and repeats the same sync', async () => {
  let release = () => {};
  wait.mockReturnValueOnce(new Promise<void>((resolve) => { release = resolve; }));
  sync.mockResolvedValueOnce(held(2)).mockResolvedValueOnce(report([], 3));
  expect((await runProjectSync(1, 7))?.busy).toHaveLength(2);
  await settle();
  expect(sync).toHaveBeenCalledTimes(1);
  expect(wait.mock.calls).toEqual([[[7, 9]]]);
  expect(texts()).toEqual([['info', expect.stringContaining('api, web')]]);
  release();
  await settle();
  expect(sync.mock.calls).toEqual([[1, 7], [1, 7]]);
  expect(texts()).toHaveLength(2);
  expect(texts()[1]).toEqual(['success', expect.stringContaining('3')]);
});

it('stops after two repeats and asks to sync later', async () => {
  wait.mockResolvedValue(undefined);
  sync.mockResolvedValue(held());
  await runProjectSync(1);
  await settle();
  expect(sync).toHaveBeenCalledTimes(3);
  expect(wait).toHaveBeenCalledTimes(2);
  const shown = texts().map(([, text]) => text);
  expect(shown).toHaveLength(3);
  expect(shown[1]).toBe(shown[0]);
  expect(shown[2]).not.toBe(shown[0]);
  expect(shown[2]).toContain('api, web');
});

it('lets a new manual sync of the project replace the waiting repeat', async () => {
  let release = () => {};
  wait.mockReturnValueOnce(new Promise<void>((resolve) => { release = resolve; }));
  sync.mockResolvedValueOnce(held()).mockResolvedValue(report([]));
  await runProjectSync(1);
  await runProjectSync(2);
  await runProjectSync(1);
  release();
  await settle();
  expect(sync.mock.calls.map(([id]) => id)).toEqual([1, 2, 1]);
});

it('does not schedule a repeat for a run that finished after a newer one', async () => {
  let finish = (_: SyncResult) => {};
  sync.mockReturnValueOnce(new Promise((resolve) => { finish = resolve; })).mockResolvedValue(report([]));
  const first = runProjectSync(1);
  await runProjectSync(1);
  finish(held());
  await first;
  await settle();
  expect(wait).not.toHaveBeenCalled();
  expect(texts().map(([type]) => type)).toEqual(['success']);
});

it('shows ordinary issues beside the busy repos', async () => {
  wait.mockReturnValueOnce(new Promise(() => {}));
  sync.mockResolvedValueOnce({ ...held(), errors: [{ code: 'root_missing', subject: 'gone', detail: '/x' }] });
  await runProjectSync(1);
  expect(texts().map(([type]) => type)).toEqual(['info', 'warning']);
});

it('survives a failed wait and does not promise a repeat any more', async () => {
  wait.mockRejectedValueOnce('closed');
  sync.mockResolvedValueOnce(held());
  await runProjectSync(1);
  await settle();
  expect(sync).toHaveBeenCalledTimes(1);
  expect(texts().map(([type]) => type)).toEqual(['info', 'info']);
  expect(texts()[1][1]).toContain('api, web');
  expect(texts()[1][1]).not.toBe(texts()[0][1]);
});
