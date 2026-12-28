// T-000347: one GitHub query for the branches of every shared repo. The backend
// used to fetch each of them twice a minute; now it looks only where something
// moved. Without an answer (no token, offline, a repo the token cannot see) the
// backend falls back to fetching.
import { Octokit } from '@octokit/rest';
import { get } from 'svelte/store';
import { pat } from './settings';
import { refreshShared } from './shared';
import { listSharedHeadTargets, submitSharedHeads } from '$lib/api/tauri-commands/sync';
import type { PublishedHeads } from '$lib/types';

const POLL_MS = 30_000;
/** Repos per query: keeps one answer small on a large portfolio. */
const CHUNK = 25;

interface RefsAnswer {
  visibility?: 'PUBLIC' | 'PRIVATE' | 'INTERNAL' | null;
  refs: {
    nodes: { name: string; target: { oid: string } | null }[];
    pageInfo: { hasNextPage: boolean };
  } | null;
}
type Answer = Record<string, RefsAnswer | null>;

export function buildHeadsQuery(repos: string[]): { query: string; variables: Record<string, string> } {
  const variables: Record<string, string> = {};
  const fields = repos.map((full, i) => {
    const [owner, name] = full.split('/');
    variables[`o${i}`] = owner;
    variables[`n${i}`] = name;
    return `r${i}: repository(owner: $o${i}, name: $n${i}) { visibility refs(refPrefix: "refs/heads/", first: 100) { nodes { name target { oid } } pageInfo { hasNextPage } } }`;
  });
  const params = repos.map((_, i) => `$o${i}: String!, $n${i}: String!`).join(', ');
  return { query: `query(${params}) { ${fields.join(' ')} }`, variables };
}

/** What GitHub said about each repo. A partial branch list would hide a moved
 *  branch, so it is left out; the visibility counts on its own (T-000345). */
export function readHeads(repos: string[], answer: Answer): PublishedHeads[] {
  return repos.flatMap((repo, i) => {
    const found = answer[`r${i}`];
    if (!found) return [];
    const seen = found.visibility ?? null;
    const refs = found.refs && !found.refs.pageInfo.hasNextPage ? found.refs : null;
    if (!refs && !seen) return [];
    const heads: Record<string, string> = {};
    for (const node of refs?.nodes ?? []) if (node.target) heads[node.name] = node.target.oid;
    return [{ repo, heads: refs ? heads : null, public: seen === null ? null : seen === 'PUBLIC' }];
  });
}

export async function refreshSharedHeads(): Promise<void> {
  const token = get(pat);
  if (!token) return;
  const repos = (await listSharedHeadTargets()).filter((r) => r.split('/').length === 2);
  if (repos.length === 0) return;
  const client = new Octokit({
    auth: token,
    request: { signal: AbortSignal.timeout(20_000) },
  });
  const answers: PublishedHeads[] = [];
  for (let at = 0; at < repos.length; at += CHUNK) {
    const chunk = repos.slice(at, at + CHUNK);
    const { query, variables } = buildHeadsQuery(chunk);
    try {
      answers.push(...readHeads(chunk, await client.graphql<Answer>(query, variables)));
    } catch (e) {
      // One unreachable repo fails the query but keeps the other answers.
      const partial = (e as { data?: Answer | null }).data;
      if (partial) answers.push(...readHeads(chunk, partial));
    }
  }
  if (token !== get(pat) || answers.length === 0) return;
  if (await submitSharedHeads(answers)) await refreshShared();
}

let timer: ReturnType<typeof setInterval> | undefined;
let busy = false;

export function startSharedHeads(): void {
  if (timer) return;
  const poll = async () => {
    if (busy) return;
    busy = true;
    try { await refreshSharedHeads(); }
    catch { /* offline or IPC unavailable: the backend fetches as before */ }
    finally { busy = false; }
  };
  void poll();
  timer = setInterval(() => { void poll(); }, POLL_MS);
}
