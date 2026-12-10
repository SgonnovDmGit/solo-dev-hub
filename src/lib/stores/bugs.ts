import { writable, get } from 'svelte/store';
import type { BugView } from '$lib/types';
import {
  ensureBugsMigrated,
  reconcileBugsForRepo,
  readBugsFromDb,
  countConfirmedBugs,
  createBug,
  updateBugFields,
  deleteBug,
  resolveBug,
  rejectBug,
  reopenBug,
} from '$lib/api/tauri-commands';
import { addToast } from './ui';
import { tf, t } from '$lib/i18n';
import { bugRefusalMessage } from '$lib/utils/bug-refusal';

export const bugs = writable<BugView[]>([]);
export const bugWarnings = writable<string[]>([]);
export const showConfirmed = writable<boolean>(false);
export const confirmedCount = writable<number>(0);

let currentRepoId: number | null = null;
// H1 review-fix: tracked alongside currentRepoId so refreshBugs can skip
// reconcile for remote-only repos (no local_path → bugs_migrated_at IS
// NULL → reconcile errors with "not migrated yet"). Earlier refreshBugs
// called reconcile unconditionally → error toast on every bug-tab remount.
let currentRepoHasLocalPath = false;
let selection = 0;
let readRequest = 0;
let loading: Promise<void> | null = null;

function proofNotice(err: unknown): string | null | undefined {
  const text = String(err);
  if (text.startsWith('chronology_wait:') || text.startsWith('chronology_unverified:')) {
    console.warn('Bug list chronology:', text);
    return null;
  }
  if (text.startsWith('chronology_branch:')) {
    return tf('bugs.switchBranch', text.slice('chronology_branch:'.length));
  }
  return undefined;
}

function reportBugWrite(err: unknown): void {
  const notice = proofNotice(err);
  if (notice === null) {
    addToast(t('bugs.saveWaiting'), 'info');
  } else if (notice) {
    addToast(notice, 'error');
  } else {
    const instruction = bugFormatInstruction(err) ?? bugRefusalMessage(err, tf);
    if (instruction) {
      addToast(instruction, 'error');
    } else {
      console.warn('Bug operation did not finish:', err);
      addToast(t('bugs.writeIncomplete'), 'info');
    }
  }
}

function bugFormatInstruction(err: unknown): string | undefined {
  const text = String(err);
  const duplicate = /^bug_local_duplicate:(.+)$/.exec(text);
  if (duplicate) return tf('bugs.fixDuplicate', duplicate[1]);
  const invalidId = /^bug_local_invalid_id:(.*)$/.exec(text);
  if (invalidId) return tf('bugs.fixInvalidId', invalidId[1]);
  if (text === 'bug_invalid_rows') return t('bugs.fixInvalidRows');
}
/**
 * v0.16.0 load flow — DB-centric. Triggered on bug-tab open or repo switch.
 * Read DB immediately, then reconcile once. A shared checkout that still
 * awaits proof keeps the last imported list; the worker invalidates it
 * independently of this tab's reconciliation.
 *
 * If the repo has no `local_path`, migration/reconcile are skipped — the DB
 * still holds whatever was created via the app UI.
 */
export async function loadBugsForRepo(repoId: number, hasLocalPath: boolean): Promise<void> {
  if (currentRepoId === repoId && currentRepoHasLocalPath === hasLocalPath) {
    return loading ?? Promise.resolve();
  }
  clearBugs();
  currentRepoId = repoId;
  currentRepoHasLocalPath = hasLocalPath;
  const firstRead = reloadBugsList();
  await refreshBugs(false);
  await firstRead;
}

/**
 * Refresh retries an unfinished migration before reconciling and rereading.
 */
export async function refreshBugs(manual = true): Promise<void> {
  if (currentRepoId === null) return;
  if (loading) return loading;
  const repoId = currentRepoId;
  const generation = selection;
  const hasLocalPath = currentRepoHasLocalPath;
  const promise = (async () => {
    try {
      if (hasLocalPath) {
        const report = await ensureBugsMigrated(repoId);
        await reconcileBugsForRepo(repoId);
        if (manual && generation === selection && !report.already && report.imported > 0) {
          addToast(tf('bugs.migrationToast', report.imported, report.confirmed_archived), 'success');
        }
      }
      if (generation === selection) bugWarnings.set([]);
    } catch (err) {
      if (generation !== selection) return;
      const notice = proofNotice(err);
      const instruction = notice ?? bugFormatInstruction(err);
      if (instruction) bugWarnings.set([instruction]);
      else {
        console.warn('Bug list refresh:', err);
      }
    } finally {
      if (generation === selection) await reloadBugsList();
    }
  })();
  loading = promise;
  try { await promise; } finally { if (loading === promise) loading = null; }
}

/**
 * Re-read bugs from DB for current repo without a full reconcile.
 * Used after local mutations (create/update/resolve/reject/delete) where
 * backend has already regenerated MD — we just need to refresh the UI list.
 */
export async function reloadBugsList(repoId = currentRepoId): Promise<void> {
  if (repoId === null || repoId !== currentRepoId) return;
  const generation = selection;
  const request = ++readRequest;
  const include = get(showConfirmed);
  try {
    const [list, count] = await Promise.all([readBugsFromDb(repoId, include), countConfirmedBugs(repoId)]);
    if (generation !== selection || request !== readRequest) return;
    bugs.set(list);
    confirmedCount.set(count);
  } catch (err) {
    console.warn('Read bug snapshot:', err);
  }
}

export async function toggleShowConfirmed(): Promise<void> {
  showConfirmed.update((v) => !v);
  await reloadBugsList();
}

export async function addBug(
  description: string = '',
  severity: string = 'medium',
  category: string = 'other',
): Promise<void> {
  if (currentRepoId === null) return;
  try {
    await createBug(currentRepoId, description, severity, category);
    await reloadBugsList();
  } catch (err) { reportBugWrite(err); }
}

export async function editBug(
  displayId: string,
  description?: string,
  severity?: string,
  category?: string,
  comment?: string,
): Promise<boolean> {
  if (currentRepoId === null) return false;
  try {
    await updateBugFields(currentRepoId, displayId, {
      description,
      severity,
      category,
      comment,
    });
    await reloadBugsList();
    return true;
  } catch (err) {
    reportBugWrite(err);
    return false;
  }
}

/** Mark bug as confirmed (✓ button). Valid from `testing` only.
 *  v0.21.1: optimistic local update — keep the just-confirmed row visible in the
 *  list (with `confirmed` status visual marker) instead of refetching from DB
 *  which would filter it out immediately. User gets "yes, the click registered"
 *  feedback. Manual Refresh re-reads from DB and the row drops to the archive view.
 */
export async function confirmBug(displayId: string): Promise<void> {
  if (currentRepoId === null) return;
  const generation = selection;
  try {
    await resolveBug(currentRepoId, displayId);
    if (generation !== selection) return;
    const today = new Date().toISOString().slice(0, 10);
    bugs.update((list) => list.map((b) =>
      b.id === displayId ? { ...b, status: 'confirmed', confirmed_at: today } : b,
    ));
    confirmedCount.update((n) => n + 1);
  } catch (err) {
    reportBugWrite(err);
  }
}

/** Mark bug as rejected (✗ button). Valid from `testing` only.
 *  If `comment` is provided, updates the comment first (in the same flow).
 */
export async function rejectBugWithComment(displayId: string, comment?: string): Promise<boolean> {
  if (currentRepoId === null) return false;
  const id = currentRepoId;
  try {
    if (comment && comment.trim().length > 0) {
      await updateBugFields(id, displayId, { comment: comment.trim() });
    }
    await rejectBug(id, displayId);
    await reloadBugsList(id);
    return true;
  } catch (err) {
    reportBugWrite(err);
    return false;
  }
}

/** T-000130: reopen a confirmed-or-rejected bug back to `testing` so the user
 *  can undo an accidental ✓/✗ verdict. `fix_attempts` preserved on backend —
 *  reopen is a verdict rollback, not a new fix attempt. Refreshes the list
 *  from DB so the bug rejoins the active set (or stays visible if the
 *  "Показать закрытые" toggle is on). */
export async function reopenBugAction(displayId: string): Promise<void> {
  if (currentRepoId === null) return;
  try {
    await reopenBug(currentRepoId, displayId);
    await reloadBugsList();
  } catch (err) {
    reportBugWrite(err);
  }
}

/** Hard-delete a bug — UI only offers this on `status='created'` (accidental
 *  creation). For real closed bugs, use confirmBug (soft-archive for history). */
export async function removeBug(displayId: string): Promise<void> {
  if (currentRepoId === null) return;
  try {
    await deleteBug(currentRepoId, displayId);
    await reloadBugsList();
  } catch (err) {
    reportBugWrite(err);
  }
}

export function clearBugs(): void {
  selection++;
  loading = null;
  bugs.set([]);
  bugWarnings.set([]);
  confirmedCount.set(0);
  currentRepoId = null;
}
