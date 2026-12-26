/**
 * T-000337: a deploy keeps using an environment secret for as long as GitHub has
 * it. Delete it there first and call `commit` (the local "off" switch) only once
 * it is really gone. An already missing secret counts as gone.
 */
export async function withoutOverride(
  removeFromGitHub: () => Promise<void>,
  commit: () => Promise<void>,
): Promise<void> {
  try {
    await removeFromGitHub();
  } catch (e) {
    if ((e as { status?: number } | null)?.status !== 404) throw e;
  }
  await commit();
}
