import { Octokit } from '@octokit/rest';
import { get } from 'svelte/store';
import { pat } from './settings';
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

export async function refreshTopologyEvidence(): Promise<void> {
  const token = get(pat);
  if (!token) return;
  const pending = await listTopologyEvidenceRequests();
  if (!pending.length) return;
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
  const cache = new Map<string, Fact | null>();
  for (const request of pending) {
    if (token !== get(pat)) return;
    const repos: Fact[] = [];
    if (account?.login.toLowerCase() === request.account) {
      for (const expected of request.repos) {
        const key = `${expected.full_name}:${expected.github_id}`;
        if (!cache.has(key)) cache.set(key, await inspect(client, expected));
        const fact = cache.get(key);
        if (fact) repos.push(fact);
      }
    }
    if (token !== get(pat)) return;
    await submitTopologyEvidence(request.request_id, { account, repos });
  }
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
