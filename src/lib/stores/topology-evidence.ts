import { Octokit } from '@octokit/rest';
import { get } from 'svelte/store';
import { pat } from './settings';
import { getPat } from '$lib/api/tauri-commands/misc';
import {
  listTopologyEvidenceRequests, submitTopologyEvidence,
  type TopologyEvidence, type TopologyEvidenceRequest,
} from '$lib/api/tauri-commands/projects';

type Fact = TopologyEvidence['repos'][number];

async function inspect(
  client: Octokit,
  expected: TopologyEvidenceRequest['repos'][number],
): Promise<Fact | null> {
  const [owner, repo, extra] = expected.full_name.split('/');
  if (extra !== undefined || !/^[a-z0-9-]{1,39}$/.test(owner) || !/^[a-z0-9_.-]{1,100}$/.test(repo)) return null;
  try {
    const response = await client.repos.get({ owner, repo });
    const data = response.data;
    if (data.full_name.toLowerCase() !== expected.full_name
      || (expected.github_id !== null && data.id !== expected.github_id)) return null;
    // An ordinary successful authenticated GET is not a visibility or
    // audience proof. In particular, never fold internal into private.
    let visibility: Fact['visibility'] = 'unknown';
    if (data.visibility === 'public' && data.private === false) visibility = 'public';
    if (data.visibility === 'private' && data.private === true) visibility = 'private';
    if (data.visibility === 'internal') visibility = 'internal';
    return { full_name: data.full_name, github_id: data.id,
      can_administer: data.permissions?.admin === true, visibility };
  } catch {
    return null;
  }
}

async function authenticatedEvidence(token: string) {
  const client = new Octokit({
    auth: token,
    request: {
      signal: AbortSignal.timeout(65_000),
      fetch: (input: RequestInfo | URL, init?: RequestInit) =>
        fetch(input, { ...init, cache: 'no-store' }),
    },
  });
  let account: TopologyEvidence['account'] = null;
  try {
    const { data } = await client.users.getAuthenticated();
    account = { login: data.login, id: data.id };
  } catch { /* no authenticated evidence */ }
  const cache = new Map<string, Promise<Fact | null>>();
  const inspectOnce = (expected: TopologyEvidenceRequest['repos'][number]) => {
    const key = `${expected.full_name}:${expected.github_id}`;
    let request = cache.get(key);
    if (!request) {
      request = inspect(client, expected);
      cache.set(key, request);
    }
    return request;
  };
  return async (request: TopologyEvidenceRequest): Promise<TopologyEvidence> => {
    const results = account?.login.toLowerCase() === request.account
      ? await Promise.all(request.repos.map(inspectOnce))
      : [];
    return {
      account,
      repos: results.filter((fact): fact is Fact => fact !== null),
    };
  };
}

export async function refreshTopologyEvidence(): Promise<void> {
  if (!get(pat)) return;
  const pending = (await listTopologyEvidenceRequests()).filter(request => !request.private_anchor_review);
  if (!pending.length) return;
  // Read the keyring after taking the request IDs: a just-replaced PAT in a
  // cached Svelte store cannot supply evidence for the new generation.
  const token = await getPat();
  if (!token || token !== get(pat)) return;
  const evidenceFor = await authenticatedEvidence(token);
  // A slow or expired owner publication probe must not block independent
  // remote route consent. Background evidence never approves a disclosure.
  await Promise.allSettled(pending.map(async request => {
    if (token !== get(pat)) return;
    const evidence = await evidenceFor(request);
    if (token === get(pat)) await submitTopologyEvidence(request.request_id, evidence);
  }));
}

export async function approvePrivateTopology(request: TopologyEvidenceRequest): Promise<void> {
  const token = await getPat();
  if (!token || token !== get(pat) || !request.private_anchor_review) throw new Error('No current private topology review');
  const evidenceFor = await authenticatedEvidence(token);
  const evidence = await evidenceFor(request);
  if (token !== get(pat)) throw new Error('GitHub account changed during topology review');
  await submitTopologyEvidence(request.request_id, { ...evidence, approve_private_anchor: true });
}

let timer: ReturnType<typeof setInterval> | undefined;
let busy = false;

export function startTopologyEvidence(): void {
  if (timer) return;
  const poll = async () => {
    if (busy) return;
    busy = true;
    try { await refreshTopologyEvidence(); }
    catch { /* Startup or IPC unavailable; retry on the next tick. */ }
    finally { busy = false; }
  };
  void poll();
  timer = setInterval(() => { void poll(); }, 15_000);
}
