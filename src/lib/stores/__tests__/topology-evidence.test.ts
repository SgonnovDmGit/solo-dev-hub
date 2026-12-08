import { afterEach, expect, test, vi } from 'vitest';
import { get } from 'svelte/store';

const ipc = vi.hoisted(() => ({
  list: vi.fn(),
  submit: vi.fn(),
  repo: vi.fn(),
  authenticated: vi.fn(),
}));
vi.mock('$lib/api/tauri-commands/projects', () => ({
  listTopologyEvidenceRequests: ipc.list,
  submitTopologyEvidence: ipc.submit,
}));
vi.mock('../settings', async () => {
  const { writable } = await import('svelte/store');
  return { pat: writable('existing token'), autoSyncEnabled: writable(false) };
});
vi.mock('@octokit/rest', () => ({
  Octokit: class {
    users = { getAuthenticated: ipc.authenticated };
    repos = { get: ipc.repo };
  },
}));

import { autoSyncEnabled } from '../settings';
import { refreshTopologyEvidence, startTopologyEvidence } from '../topology-evidence';

afterEach(() => { vi.clearAllMocks(); vi.useRealTimers(); });

const request = { request_id: 'request-1', account: 'owner', project_id: 5,
  destination: 'owner/api', repos: [{ full_name: 'owner/api', github_id: 7 }] };
const response = (full_name = 'Owner/Api', id = 7) => ({ data: {
  full_name, id, visibility: 'private', private: true, permissions: { admin: true },
} });

test('cron obtains fresh authenticated evidence with ordinary autosync off', async () => {
  vi.useFakeTimers();
  expect(get(autoSyncEnabled)).toBe(false);
  ipc.list.mockResolvedValueOnce([]).mockResolvedValueOnce([request]).mockResolvedValueOnce([]);
  ipc.authenticated.mockResolvedValue({ data: { login: 'Owner', id: 1 } });
  ipc.repo.mockResolvedValue(response());
  startTopologyEvidence();
  await vi.advanceTimersByTimeAsync(15_000);
  expect(ipc.submit).toHaveBeenCalledWith(request.request_id, {
    account: { login: 'Owner', id: 1 },
    repos: [{ full_name: 'Owner/Api', github_id: 7, can_administer: true, visibility: 'private' }],
  });
  await vi.advanceTimersByTimeAsync(15_000);
  expect(ipc.authenticated).toHaveBeenCalledTimes(1);
});

test('read success does not guess missing visibility or admin permission', async () => {
  ipc.list.mockResolvedValue([request]);
  ipc.repo.mockResolvedValue({ data: { ...response().data, visibility: null, permissions: undefined } });
  await refreshTopologyEvidence();
  expect(ipc.submit.mock.calls[0][1].repos[0]).toMatchObject({
    visibility: 'unknown', can_administer: false,
  });
});

test('redirects and reused slugs supply no identity evidence', async () => {
  ipc.list.mockResolvedValue([request]);
  ipc.repo.mockResolvedValueOnce(response('Other/Api')).mockResolvedValueOnce(response('Owner/Api', 90));
  await refreshTopologyEvidence();
  await refreshTopologyEvidence();
  expect(ipc.submit.mock.calls.every(([, value]) => value.repos.length === 0)).toBe(true);
  expect(ipc.submit).toHaveBeenCalledTimes(2);
});
