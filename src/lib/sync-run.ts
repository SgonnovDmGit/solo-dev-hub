// T-000235: the two sync runs a user can start from several screens (Sync
// screen, sidebar, repo screen). The logic lives here once; callers keep only
// their own local busy flag and any follow-up reload.
import { addToast } from '$lib/stores/ui';
import { isSyncing } from '$lib/stores/repos';
import { refreshAfterSync } from '$lib/stores/shared';
import { noteManualSync } from '$lib/stores/autosync';
import { syncProjectCore, probeSharedCore } from '$lib/sync-core';
import { toastRulesFindings } from '$lib/utils/rules-report';
import { toastSyncIssues, visibleSyncIssues } from '$lib/utils/sync-issues';
import { tf } from '$lib/i18n';
import { waitForRepos } from '$lib/api/tauri-commands';
import { holdLine } from '$lib/utils/shared-mode';
import type { BusyRepo, SyncResult } from '$lib/types';

// T-000227: the toast-free core (sync + administrator checks + at most one re-run).
export { syncProjectCore, probeSharedCore } from '$lib/sync-core';

// T-000334: the last manual run of each project. Only that run may repeat itself,
// so a new manual sync cancels the retry of an earlier one.
const lastRun = new Map<number, symbol>();
const MAX_BUSY_RETRIES = 2;

/**
 * Sync one project and report the outcome in toasts. Resolves to the result,
 * or null when the sync threw (the error is already toasted). When other
 * operations held some of the repos, the sync repeats itself later.
 */
export async function runProjectSync(projectId: number, focusRepo?: number): Promise<SyncResult | null> {
  const run = Symbol();
  lastRun.set(projectId, run);
  return syncAndReport(projectId, focusRepo, run, MAX_BUSY_RETRIES);
}

async function retryWhenFree(
  projectId: number, focusRepo: number | undefined, run: symbol, busy: BusyRepo[], retries: number,
): Promise<void> {
  try {
    await waitForRepos(busy.map((r) => r.id));
  } catch (e) {
    console.warn('Waiting for busy repositories:', e);
    if (lastRun.get(projectId) === run) toastBusy('sync.stillBusy', busy);
    return;
  }
  if (lastRun.get(projectId) === run) await syncAndReport(projectId, focusRepo, run, retries);
}

function toastBusy(key: 'sync.busy' | 'sync.stillBusy', busy: BusyRepo[]): void {
  addToast(tf(key, busy.map((r) => r.name).join(', ')), 'info');
}

async function syncAndReport(
  projectId: number, focusRepo: number | undefined, run: symbol, retries: number,
): Promise<SyncResult | null> {
  // T-000136: reset the auto-sync elapsed clock so the next timed run waits a
  // full interval after this manual sync.
  noteManualSync();
  try {
    const result = await syncProjectCore(projectId, focusRepo);
    const msgKey = result.migrated > 0 ? 'sync.syncCompleteFull' : 'sync.syncComplete';
    const msg =
      result.migrated > 0
        ? tf(msgKey, result.copied, result.responses, result.migrated)
        : tf(msgKey, result.copied, result.responses);
    if (result.busy.length > 0) {
      // A superseded run stays silent here: the newer one reports the project.
      if (lastRun.get(projectId) === run) {
        toastBusy(retries > 0 ? 'sync.busy' : 'sync.stillBusy', result.busy);
        if (retries > 0) void retryWhenFree(projectId, focusRepo, run, result.busy, retries - 1);
      }
    } else if (!result.errors.length) addToast(msg, 'success');
    const issues = visibleSyncIssues(result.errors);
    if (result.errors.length && (result.copied > 0 || result.responses > 0 || result.migrated > 0)) {
      addToast(tf('sync.partial', result.copied, result.responses, result.migrated), 'info');
    }
    if (issues.length > 0) {
      // T-000198: one translated line per issue under a counted header.
      const header = tf('sync.errors', issues.length);
      toastSyncIssues(`${header}\n{0}`, issues, 'warning');
    }
    // T-000362: what stands in the way of letters is named at once to whoever asked.
    const reasons = (result.holds ?? []).map((hold) => {
      const { textKey, params } = holdLine(hold);
      return `${hold.repo}: ${tf(textKey, ...params)}`;
    });
    if (reasons.length > 0) addToast(reasons.join('\n'), 'warning');
    // F-000039: report REQ pairs auto-closed via .impl.md acknowledgement.
    if (result.auto_closed.length > 0) {
      addToast(tf('sync.autoClosed', result.auto_closed.length), 'info');
    }
    // T-000137: report repos where synced cross-repo files were auto-committed.
    if (result.committed.length > 0) {
      addToast(tf('sync.committed', result.committed.length), 'info');
    }
    // T-000205 / T-000207: a rule taken back out of a repo's flagged copy now
    // applies to the whole portfolio, and a lost marker means an edit never
    // arrived. Nothing verifies the approval behind a flag, so both are always
    // named.
    toastRulesFindings({ taken: result.rules_taken, lost: result.rules_lost, superseded: [] });
    return result;
  } catch (e) {
    console.warn('Project sync:', e);
    const auth = String(e).startsWith('Auth:');
    addToast(tf(auth ? 'sync.authRequired' : 'sync.notCompleted'), auth ? 'error' : 'info');
    return null;
  } finally {
    // F-000044: statuses of shared repos are settled by the sync, and it may
    // have linked a contributor's repo to a project.
    void refreshAfterSync();
  }
}

/**
 * F-000044: a contributor who has no project yet has nothing to press a
 * project sync on. Probe the repos that are in no shared project for the
 * owner's structure; the backend runs the sync of every project they land in,
 * which also sends the join request.
 */
export async function runSharedProbe(repoId?: number): Promise<void> {
  isSyncing.set(true);
  try {
    const result = await probeSharedCore(repoId);
    const issues = visibleSyncIssues(result.errors, repoId == null);
    if (issues.length > 0) {
      const header = tf('sync.errors', issues.length);
      toastSyncIssues(`${header}\n{0}`, issues, 'warning');
    }
  } catch (err) {
    console.warn('Shared discovery:', err);
    if (repoId != null) addToast(tf('sync.notCompleted'), 'info');
  } finally {
    isSyncing.set(false);
    await refreshAfterSync();
  }
}
