import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { get } from 'svelte/store';

const ipc = vi.hoisted(() => ({
  list: vi.fn(),
  submit: vi.fn(),
  repo: vi.fn(),
  authenticated: vi.fn(),
  getPat: vi.fn(),
}));
vi.mock('$lib/api/tauri-commands/misc', () => ({ getPat: ipc.getPat }));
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
import { approvePrivateTopology, refreshTopologyEvidence, startTopologyEvidence } from '../topology-evidence';

afterEach(() => { vi.resetAllMocks(); vi.useRealTimers(); });

const authenticated = { data: { login: 'Owner', id: 1 } };
beforeEach(() => {
  ipc.authenticated.mockResolvedValue(authenticated);
  ipc.submit.mockResolvedValue(undefined);
  ipc.getPat.mockResolvedValue('existing token');
});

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

test('fresh probe cannot use a PAT that was replaced in the keyring', async () => {
  ipc.list.mockResolvedValue([request]);
  ipc.getPat.mockResolvedValue('new keyring token');
  await refreshTopologyEvidence();
  expect(ipc.getPat).toHaveBeenCalledTimes(1);
  expect(ipc.authenticated).not.toHaveBeenCalled();
  expect(ipc.submit).not.toHaveBeenCalled();
});

test('a stale topology nonce does not prevent the exact remote route probe from settling', async () => {
  const route = {
    ...request,
    request_id: 'remote-req-2',
    repos: [...request.repos, { full_name: 'peer/service', github_id: 8 }],
  };
  ipc.list.mockResolvedValue([request, route]);
  ipc.authenticated.mockResolvedValue({ data: { login: 'Owner', id: 1 } });
  ipc.repo.mockImplementation(({ owner }) =>
    Promise.resolve(owner === 'peer' ? response('Peer/Service', 8) : response()));
  ipc.submit.mockImplementation((id: string) =>
    id === request.request_id ? Promise.reject(new Error('expired')) : Promise.resolve());
  await refreshTopologyEvidence();
  expect(ipc.repo).toHaveBeenCalledTimes(2);
  expect(ipc.submit).toHaveBeenCalledWith(route.request_id, {
    account: { login: 'Owner', id: 1 },
    repos: [
      { full_name: 'Owner/Api', github_id: 7, can_administer: true, visibility: 'private' },
      { full_name: 'Peer/Service', github_id: 8, can_administer: true, visibility: 'private' },
    ],
  });
});

test('private anchor review is skipped by polling and sends fresh evidence only on confirmation', async () => {
  const review = {
    ...request,
    request_id: 'private-review',
    private_anchor_review: { branch: 'dev', non_public_repos: ['peer/service'] },
    repos: [...request.repos, { full_name: 'peer/service', github_id: 8 }],
  };
  ipc.list.mockResolvedValue([review]);
  ipc.repo.mockImplementation(({ owner }) =>
    Promise.resolve(owner === 'peer' ? response('Peer/Service', 8) : response()));
  await refreshTopologyEvidence();
  expect(ipc.authenticated).not.toHaveBeenCalled();
  expect(ipc.submit).not.toHaveBeenCalled();

  await approvePrivateTopology(review);
  expect(ipc.authenticated).toHaveBeenCalledTimes(1);
  expect(ipc.repo).toHaveBeenCalledTimes(2);
  expect(ipc.submit).toHaveBeenCalledWith(review.request_id, {
    account: authenticated.data,
    repos: [
      { full_name: 'Owner/Api', github_id: 7, can_administer: true, visibility: 'private' },
      { full_name: 'Peer/Service', github_id: 8, can_administer: true, visibility: 'private' },
    ],
    approve_private_anchor: true,
  });
});
