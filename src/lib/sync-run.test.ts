import { beforeEach, expect, it, vi } from 'vitest';
import type { SyncIssue, SyncResult } from '$lib/types';
import { runProjectSync } from './sync-run';

const { sync, toast } = vi.hoisted(() => ({ sync: vi.fn(), toast: vi.fn() }));
vi.mock('$lib/sync-core', () => ({ syncProjectCore: sync, probeSharedCore: vi.fn() }));
vi.mock('$lib/stores/ui', () => ({ addToast: toast }));
vi.mock('$lib/stores/repos', () => ({ isSyncing: { set: vi.fn() } }));
vi.mock('$lib/stores/shared', () => ({ refreshAfterSync: vi.fn() }));
vi.mock('$lib/stores/autosync', () => ({ noteManualSync: vi.fn() }));

const defer: SyncIssue = { code: 'shared_chronology_deferred', subject: 'example/waiting' };
const report = (errors: SyncIssue[], copied = 0): SyncResult => ({
  errors, copied, responses: 0, migrated: 0, auto_closed: [], committed: [], rules_taken: [], rules_lost: [],
  admin_checks: [],
});

beforeEach(() => vi.clearAllMocks());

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
