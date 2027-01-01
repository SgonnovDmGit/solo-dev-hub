/**
 * T-000207 follow-up: auto-sync used to discard the sync result, so a rule
 * uptake was invisible and a lost hand-back marker was cleared with nobody told.
 * It now reports those (rare) rule findings; other errors stay swallowed.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { get, writable } from 'svelte/store';

const syncProject = vi.fn();
const setSharedAdminVerified = vi.fn();
const finishAutomaticSync = vi.fn(async () => ({ errors: [] }));
const waitForRepos = vi.fn();
vi.mock('$lib/api/tauri-commands', () => ({
  syncProject: (id: number) => syncProject(id),
  probeSharedRepos: vi.fn(),
  finishAutomaticSync: () => finishAutomaticSync(),
  waitForRepos: (ids: number[]) => waitForRepos(ids),
  setSharedAdminVerified: (...args: unknown[]) => setSharedAdminVerified(...args),
}));

const isRepoAdmin = vi.fn();
vi.mock('$lib/api/github', () => ({
  isRepoAdmin: (...args: unknown[]) => isRepoAdmin(...args),
}));

vi.mock('../settings', () => ({
  autoSyncEnabled: writable(true),
  autoSyncIntervalMin: writable(15),
  autoSyncLastAt: writable(null),
  saveAutoSyncLastAt: vi.fn(async () => undefined),
  pat: writable('token'),
}));

vi.mock('../projects', () => ({
  projects: writable([{ id: 7, auto_sync_enabled: true }]),
}));

const refreshAfterSync = vi.fn(async () => undefined);
vi.mock('../shared', () => ({
  refreshAfterSync: () => refreshAfterSync(),
}));

const addToast = vi.fn();
vi.mock('$lib/stores/ui', () => ({
  addToast: (...args: unknown[]) => addToast(...args),
}));

vi.mock('$lib/i18n', () => ({
  tf: (key: string, ...args: unknown[]) => `${key}: ${args.join(', ')}`,
}));

function result(extra: Record<string, unknown>) {
  return {
    copied: 0,
    responses: 0,
    migrated: 0,
    errors: [],
    auto_closed: [],
    committed: [],
    rules_taken: [],
    rules_lost: [],
    admin_checks: [],
    busy: [],
    ...extra,
  };
}

describe('auto-sync rule findings', () => {
  beforeEach(() => {
    vi.resetModules();
    vi.useFakeTimers();
    syncProject.mockReset();
    addToast.mockReset();
    refreshAfterSync.mockClear();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  async function runOneTick() {
    const { startAutoSyncTimer } = await import('../autosync');
    startAutoSyncTimer();
    await vi.advanceTimersByTimeAsync(60_000);
  }

  it('reports taken and lost rules from a background sync', async () => {
    syncProject.mockResolvedValue(
      result({ rules_taken: ['sdh-retro'], rules_lost: ['sdh-debugging (beta)'] }),
    );
    await runOneTick();
    expect(syncProject).toHaveBeenCalledWith(7);
    expect(addToast).toHaveBeenCalledWith('toast.rulesTaken: sdh-retro', 'info', { persist: true });
    expect(addToast).toHaveBeenCalledWith('toast.rulesLost: sdh-debugging (beta)', 'warning');
  });

  it('reloads repos, projects and shared states after the sync', async () => {
    syncProject.mockResolvedValue(result({}));
    await runOneTick();
    expect(refreshAfterSync).toHaveBeenCalledTimes(1);
  });

  it('keeps an ignore proposal in diagnostics without a background toast', async ({ onTestFinished }) => {
    const debug = vi.spyOn(console, 'debug').mockImplementation(() => {});
    onTestFinished(() => debug.mockRestore());
    const errors = [{
      code: 'inoutbox_ignored', subject: 'example',
      ignore: { repo_id: 7, source: '.gitignore', lines: [{ line_no: 2, text: 'docs/InOutBox/' }], snapshot_id: 'a' },
    }];
    syncProject.mockResolvedValue(result({ errors }));
    await runOneTick();
    expect(debug).toHaveBeenCalledWith('Automatic sync diagnostics:', errors);
    expect(addToast).not.toHaveBeenCalled();
  });

  it('picks up a recovered project on the running timer only after both opt-ins', async ({ onTestFinished }) => {
    const { projects } = await import('../projects');
    const { autoSyncEnabled } = await import('../settings');
    const original = get(projects);
    const enabled = get(autoSyncEnabled);
    onTestFinished(() => {
      projects.set(original);
      autoSyncEnabled.set(enabled);
    });
    const info = {
      id: 8, name: 'Info', project_type: 'microservice', description: null,
      created_at: '2026-12-24', auto_sync_enabled: false,
    };
    syncProject.mockResolvedValue(result({}));
    projects.set([]);
    await runOneTick();
    projects.set([info]);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(syncProject).not.toHaveBeenCalled();
    autoSyncEnabled.set(false);
    projects.set([{ ...info, auto_sync_enabled: true }]);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(syncProject).not.toHaveBeenCalled();
    autoSyncEnabled.set(true);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(syncProject.mock.calls).toEqual([[info.id]]);
  });

  it('commits the synced files once, after the last project and even if one failed', async ({ onTestFinished }) => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const { projects } = await import('../projects');
    const original = get(projects);
    onTestFinished(() => { warn.mockRestore(); projects.set(original); });
    projects.set([7, 8, 9].map((id) => ({ ...original[0], id })));
    finishAutomaticSync.mockClear();
    syncProject.mockResolvedValueOnce(result({})).mockRejectedValueOnce(new Error('x')).mockResolvedValue(result({}));
    await runOneTick();
    expect(syncProject).toHaveBeenCalledTimes(3);
    expect(finishAutomaticSync).toHaveBeenCalledTimes(1);
    expect(finishAutomaticSync.mock.invocationCallOrder[0]).toBeGreaterThan(syncProject.mock.invocationCallOrder[2]);
  });

  describe('with repos held by another operation', () => {
    const held = (...ids: number[]) => result({ busy: ids.map((id) => ({ id, name: `repo-${id}` })) });
    const ids = () => syncProject.mock.calls.map(([id]) => id);

    beforeEach(async () => {
      waitForRepos.mockReset();
      const { projects } = await import('../projects');
      const original = get(projects);
      projects.set([7, 8, 9].map((id) => ({ ...original[0], id })));
      syncProject
        .mockResolvedValueOnce(held(1, 2)).mockResolvedValueOnce(result({})).mockResolvedValueOnce(held(2))
        .mockResolvedValue(held(2));
      return () => projects.set(original);
    });

    it('repeats only the projects that skipped them, once', async () => {
      let release = () => {};
      waitForRepos.mockReturnValueOnce(new Promise<void>((resolve) => { release = resolve; }));
      await runOneTick();
      expect(waitForRepos.mock.calls).toEqual([[[1, 2]]]);
      expect(ids()).toEqual([7, 8, 9]);
      release();
      await vi.advanceTimersByTimeAsync(0);
      expect(ids()).toEqual([7, 8, 9, 7, 9]);
      expect(waitForRepos).toHaveBeenCalledTimes(1);
    });

    it('leaves them to the next run when they stay held', async () => {
      waitForRepos.mockReturnValueOnce(new Promise(() => {}));
      finishAutomaticSync.mockClear();
      await runOneTick();
      await vi.advanceTimersByTimeAsync(119_000);
      expect(finishAutomaticSync).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(2_000);
      expect(ids()).toEqual([7, 8, 9]);
      expect(finishAutomaticSync).toHaveBeenCalledTimes(1);
    });

    it('gives way to a manual sync', async () => {
      let release = () => {};
      waitForRepos.mockReturnValueOnce(new Promise<void>((resolve) => { release = resolve; }));
      await runOneTick();
      (await import('../autosync')).noteManualSync();
      release();
      await vi.advanceTimersByTimeAsync(0);
      expect(ids()).toEqual([7, 8, 9]);
    });
  });

  it('rests for the whole interval after a run longer than the interval', async () => {
    syncProject.mockImplementation(
      () => new Promise((done) => setTimeout(() => done(result({})), 20 * 60_000)),
    );
    await runOneTick();
    await vi.advanceTimersByTimeAsync(20 * 60_000);
    expect(refreshAfterSync).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(14 * 60_000);
    expect(syncProject).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(2 * 60_000);
    expect(syncProject).toHaveBeenCalledTimes(2);
  });

  it('stays quiet on ordinary errors and when no rule changed', async () => {
    syncProject.mockResolvedValue(result({ errors: [{ code: 'missing_counterpart', subject: 'P', target: 'server' }] }));
    await runOneTick();
    expect(syncProject).toHaveBeenCalledWith(7);
    expect(addToast).not.toHaveBeenCalled();
  });
});

// T-000227: the background timer goes through the same administrator
// verification as a manual sync.
describe('auto-sync administrator checks', () => {
  const check = { repo: 'Acme-Org/web', login: 'boss' };

  beforeEach(() => {
    vi.resetModules();
    vi.useFakeTimers();
    syncProject.mockReset();
    setSharedAdminVerified.mockReset();
    isRepoAdmin.mockReset();
    addToast.mockReset();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  async function runOneTick() {
    const { startAutoSyncTimer } = await import('../autosync');
    startAutoSyncTimer();
    await vi.advanceTimersByTimeAsync(60_000);
  }

  it('verifies the asked logins and syncs once more when one just became an admin', async () => {
    syncProject
      .mockResolvedValueOnce(result({ admin_checks: [check], copied: 1 }))
      .mockResolvedValueOnce(result({ admin_checks: [check], copied: 2 }));
    isRepoAdmin.mockResolvedValue(true);
    setSharedAdminVerified.mockResolvedValue(true);
    await runOneTick();
    expect(isRepoAdmin).toHaveBeenCalledWith('token', 'Acme-Org', 'web', 'boss');
    expect(setSharedAdminVerified).toHaveBeenCalledWith('Acme-Org/web', 'boss', true);
    // exactly one re-run, even though the second result asks again
    expect(syncProject).toHaveBeenCalledTimes(2);
  });

  it('does not sync again when nobody newly became an admin', async () => {
    syncProject.mockResolvedValue(result({ admin_checks: [check] }));
    isRepoAdmin.mockResolvedValue(true);
    setSharedAdminVerified.mockResolvedValue(false);
    await runOneTick();
    expect(setSharedAdminVerified).toHaveBeenCalledTimes(1);
    expect(syncProject).toHaveBeenCalledTimes(1);
  });

  it('writes nothing when the GitHub call fails', async () => {
    syncProject.mockResolvedValue(result({ admin_checks: [check] }));
    isRepoAdmin.mockRejectedValue(new Error('403'));
    await runOneTick();
    expect(setSharedAdminVerified).not.toHaveBeenCalled();
    expect(syncProject).toHaveBeenCalledTimes(1);
  });
});
