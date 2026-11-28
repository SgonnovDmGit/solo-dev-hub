import { get } from 'svelte/store';
import { expect, it, vi } from 'vitest';
import type { DashboardData } from '$lib/types';
import { dashboardData, reconcileProgress, refreshDashboard } from '../dashboard';

const api = vi.hoisted(() => ({ readDashboard: vi.fn(), reconcileAllProjects: vi.fn() }));
vi.mock('$lib/api/tauri-commands', () => api);

it('shows a snapshot while reconciling, shares the job across mounts and then reads the updated data', async () => {
  const old = { active_bugs: { value: 1 } } as DashboardData;
  const fresh = { active_bugs: { value: 2 } } as DashboardData;
  api.readDashboard.mockResolvedValueOnce(old).mockResolvedValueOnce(fresh);
  let finish!: () => void;
  api.reconcileAllProjects.mockImplementation((progress) => {
    progress([1, 3]);
    return new Promise(resolve => { finish = () => resolve({ repos_scanned: 3, errors: [] }); });
  });
  const first = refreshDashboard();
  await Promise.resolve();
  expect(get(dashboardData)).toBe(old);
  expect(get(reconcileProgress)).toEqual([1, 3]);
  expect(refreshDashboard()).toBe(first);
  expect(api.reconcileAllProjects).toHaveBeenCalledTimes(1);
  finish();
  await first;
  expect(get(reconcileProgress)).toBeNull();
  expect(get(dashboardData)).toBe(fresh);
});
