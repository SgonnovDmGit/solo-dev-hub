/** What the repo screen's Sync button runs for a repo. */
export type SyncAction = { kind: 'project'; projectId: number } | { kind: 'probe' };

/**
 * Enrollment belongs to the repository, whether or not a local project exists.
 */
export function chooseSyncAction(projectId: number | null | undefined, pending = false): SyncAction {
  return projectId != null && !pending ? { kind: 'project', projectId } : { kind: 'probe' };
}
