import { writable, get } from 'svelte/store';
import type { Repository } from '$lib/types';
import {
  listAllRepos as tauriListAllRepos,
  upsertRepository,
  assignRepository as tauriAssignRepository,
  getAutocommitBranch,
  setAutocommitBranch,
  listRepoSharedStates,
  getSetting,
  setSetting,
} from '$lib/api/tauri-commands';
import { fetchAllRepos, listBranches, splitRepoFullName, type GitHubRepo } from '$lib/api/github';
import { shouldBackfillAutocommit } from '$lib/utils/autocommit-backfill';
import { centerErrorMessage } from '$lib/utils/center-errors';
import { addToast } from './ui';
import { t, tf } from '$lib/i18n';

export const allRepos = writable<Repository[]>([]);
export const isSyncing = writable<boolean>(false);

// T-000227: repos the token's user administers (lower-cased full names), from
// the last repo-list fetch. Decides where the shared-mode switch is offered: an
// organization's repo has no owner login to compare with. Persisted so the
// switch is there before the first fetch of a session.
const ADMIN_REPOS_KEY = 'github_admin_repos';
export const adminRepos = writable<Set<string>>(new Set());

async function loadAdminRepos(): Promise<void> {
  try {
    const raw = await getSetting(ADMIN_REPOS_KEY);
    const list: unknown = raw ? JSON.parse(raw) : [];
    if (Array.isArray(list)) adminRepos.set(new Set(list.filter((x): x is string => typeof x === 'string')));
  } catch {
    // Unreadable: the switch shows for owned repos only until the next fetch.
  }
}

async function saveAdminRepos(fetched: GitHubRepo[]): Promise<void> {
  const list = fetched.filter((r) => r.admin).map((r) => r.full_name.toLowerCase());
  adminRepos.set(new Set(list));
  try {
    await setSetting(ADMIN_REPOS_KEY, JSON.stringify(list));
  } catch {
    // Kept in memory for this session.
  }
}

// Ambiguous merge cases queued from B-007 sync: 2+ local-only records matched by basename.
// Consumed by <MergeChoiceDialog> in +page.svelte.
export type AmbiguousMergeCase = {
  github_name: string;
  github_url: string | null;
  description: string | null;
  language: string | null;
  last_pushed_at: string | null;
  github_id: number | null;
  candidates: Repository[];
};
export const pendingMergeCases = writable<AmbiguousMergeCase[]>([]);

let loadGeneration = 0;

export async function loadAllRepos(): Promise<void> {
  const generation = ++loadGeneration;
  try {
    const data = await tauriListAllRepos();
    if (generation !== loadGeneration) return;
    allRepos.set(data);
  } catch (err) {
    if (generation !== loadGeneration) return;
    addToast(tf('toast.failedToLoadRepos', String(err)), 'error');
  }
  await loadAdminRepos();
}

// B-000028: portfolio-wide default — right after repos load, sweep every GitHub
// repo whose auto-commit branch is still empty and set it to `dev` when the repo
// has one (the integration branch for this workflow), instead of only defaulting
// when the user opens that repo's detail screen. Idempotent and self-limiting:
// once a repo is set, the cheap IPC check short-circuits before any GitHub call,
// so later startups don't re-fetch branches. Runs in the background; per-repo
// failures (no access / offline) are skipped silently.
// F-000044: contributor / pending repos and repos owned by someone else are
// skipped — `dev` there is the owner's branch, a helper picks their own.
export async function backfillAutocommitDevBranch(token: string): Promise<void> {
  // Without the shared roles a contributor repo could not be told apart: skip the sweep.
  let states: Awaited<ReturnType<typeof listRepoSharedStates>>;
  try {
    states = await listRepoSharedStates();
  } catch {
    return;
  }
  const login = await getSetting('github_login').catch(() => null);
  const sharedById = new Map(states.map((s) => [s.repo_id, s]));
  const repos = get(allRepos).filter((r) =>
    shouldBackfillAutocommit(r.github_name, sharedById.get(r.id), login),
  );
  await Promise.all(
    repos.map(async (r) => {
      try {
        const current = await getAutocommitBranch(r.id);
        if (current && current.trim() !== '') return; // already configured — leave it
        const { owner, repo: name } = splitRepoFullName(r.github_name!);
        const branches = await listBranches(token, owner, name);
        if (branches.some((b) => b.name === 'dev')) {
          await setAutocommitBranch(r.id, 'dev');
        }
      } catch {
        // No access / offline for this repo — skip; the field stays empty.
      }
    }),
  );
}

/**
 * Returns the complete list the token sees when the sync succeeded, or null
 * when it failed (a partial list must never drive a cleanup).
 */
export async function syncFromGitHub(token: string): Promise<GitHubRepo[] | null> {
  isSyncing.set(true);
  try {
    const githubRepos = await fetchAllRepos(token);
    await saveAdminRepos(githubRepos);

    let upsertedCount = 0;
    const ambiguousCases: AmbiguousMergeCase[] = [];
    for (const repo of githubRepos) {
      const outcome = await upsertRepository(
        repo.full_name,
        repo.html_url ?? null,
        repo.description ?? null,
        repo.language ?? null,
        repo.pushed_at ?? null,
        repo.id
      );
      upsertedCount++;
      if (outcome.kind === 'merged') {
        addToast(tf('toast.repoMerged', outcome.repo.github_name ?? '', outcome.local_path), 'success');
      } else if (outcome.kind === 'ambiguous') {
        ambiguousCases.push({
          github_name: outcome.github_name,
          github_url: outcome.github_url,
          description: outcome.description,
          language: outcome.language,
          last_pushed_at: outcome.last_pushed_at,
          github_id: outcome.github_id,
          candidates: outcome.candidates,
        });
      }
    }

    const updated = await tauriListAllRepos();
    allRepos.set(updated);

    if (ambiguousCases.length > 0) {
      pendingMergeCases.update((q) => [...q, ...ambiguousCases]);
    }

    addToast(tf('toast.syncedRepos', upsertedCount), 'success');
    return githubRepos;
  } catch (err) {
    const message = String(err);
    if (message.includes('401') || message.includes('Unauthorized')) {
      addToast(t('toast.syncFailed401'), 'error');
    } else if (message.includes('403') || message.includes('Forbidden')) {
      addToast(t('toast.syncFailed403'), 'error');
    } else {
      addToast(tf('toast.syncFailed', String(err)), 'error');
    }
    return null;
  } finally {
    isSyncing.set(false);
  }
}

export async function assignRepo(
  id: number,
  projectId: number | null,
  role: string | null
): Promise<Repository | null> {
  // VB-005: Only one server allowed per project
  if (role === 'server' && projectId !== null) {
    const currentRepos = get(allRepos);
    const existingServer = currentRepos.find(
      (r) => r.project_id === projectId && r.role === 'server' && r.id !== id
    );
    if (existingServer) {
      addToast(t('toast.serverAlreadyExists'), 'error');
      return null;
    }
  }

  try {
    const updated = await tauriAssignRepository(id, projectId, role);
    allRepos.update((list) => list.map((r) => (r.id === id ? updated : r)));
    return updated;
  } catch (err) {
    addToast(centerErrorMessage(err) ?? tf('toast.failedToAssignRepo', String(err)), 'error');
    return null;
  }
}
