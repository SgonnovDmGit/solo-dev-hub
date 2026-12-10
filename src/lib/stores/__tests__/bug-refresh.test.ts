import { get } from 'svelte/store';
import { afterEach, expect, it, vi } from 'vitest';
import type { BugView } from '$lib/types';
import { bugs, bugWarnings, clearBugs, editBug, loadBugsForRepo, refreshBugs, reloadBugsList } from '../bugs';

const api = vi.hoisted(() => ({
  ensureBugsMigrated: vi.fn(),
  reconcileBugsForRepo: vi.fn(),
  readBugsFromDb: vi.fn(),
  countConfirmedBugs: vi.fn(async () => 0),
  updateBugFields: vi.fn(),
}));
vi.mock('$lib/api/tauri-commands', () => api);
const row = (id: string) => ({ id } as BugView);

afterEach(() => {
  clearBugs();
  vi.clearAllMocks();
});

it('shows the checked snapshot during proof wait and rereads it without a second reconciliation', async () => {
  api.readBugsFromDb.mockResolvedValue([row('old')]);
  api.ensureBugsMigrated.mockRejectedValueOnce('chronology_wait:awaiting committed owner chronology');
  await loadBugsForRepo(1, true);
  expect(get(bugs)).toEqual([row('old')]);
  expect(get(bugWarnings)).toEqual([]);
  api.readBugsFromDb.mockResolvedValue([row('incoming')]);
  await reloadBugsList(1);
  expect(get(bugs)).toEqual([row('incoming')]);
  expect(api.ensureBugsMigrated).toHaveBeenCalledTimes(1);
  expect(api.reconcileBugsForRepo).not.toHaveBeenCalled();
});

it('retries initial migration on Refresh and clears the duplicate warning', async () => {
  api.readBugsFromDb.mockResolvedValue([]);
  api.ensureBugsMigrated.mockRejectedValueOnce('bug_local_duplicate:B-001');
  await loadBugsForRepo(1, true);
  expect(get(bugWarnings).join()).toContain('B-001');
  api.ensureBugsMigrated.mockResolvedValueOnce({ imported: 1, confirmed_archived: 0, already: false });
  api.readBugsFromDb.mockResolvedValue([row('B-000001')]);
  await refreshBugs();
  expect(api.ensureBugsMigrated).toHaveBeenCalledTimes(2);
  expect(api.reconcileBugsForRepo).toHaveBeenCalledWith(1);
  expect(get(bugs)).toEqual([row('B-000001')]);
  expect(get(bugWarnings)).toEqual([]);
});

it('does not replace the selected repository with a late snapshot or discard a refused edit', async () => {
  api.readBugsFromDb.mockImplementation(async (id: number) => [row(String(id))]);
  await loadBugsForRepo(1, false);
  let finish!: (rows: BugView[]) => void;
  api.readBugsFromDb.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  const old = reloadBugsList(1);
  await loadBugsForRepo(2, false);
  finish([row('stale')]);
  await old;
  expect(get(bugs)).toEqual([row('2')]);
  api.updateBugFields.mockRejectedValueOnce('chronology_unverified:no proven owner activation');
  expect(await editBug('2', 'draft')).toBe(false);
  expect(get(bugs)).toEqual([row('2')]);
});
