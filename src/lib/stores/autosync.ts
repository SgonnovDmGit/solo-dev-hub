// T-000136: background auto-sync timer. Fixed 60s check cadence; an actual
// sync run is gated on (master enabled) AND (configured interval elapsed since
// the last run, manual or auto) AND (no run currently in flight). Per-project
// opt-in via project.auto_sync_enabled. Errors are swallowed per-project so a
// failing repo doesn't spam toasts every tick.
import { get } from 'svelte/store';
import { autoSyncEnabled, autoSyncIntervalMin, autoSyncLastAt, saveAutoSyncLastAt } from './settings';
import { projects } from './projects';
import { syncProjectCore } from '$lib/sync-core';
import { finishAutomaticSync, waitForRepos } from '$lib/api/tauri-commands';
import { toastRulesFindings } from '$lib/utils/rules-report';
import { refreshAfterSync } from './shared';

const CHECK_INTERVAL_MS = 60_000;
// A stuck operation must not stop automatic syncs: the next run tries again.
const BUSY_WAIT_MS = 2 * 60_000;
let timer: ReturnType<typeof setInterval> | null = null;
let running = false;
let lastRunMs = 0;
let manualRuns = 0;

export function startAutoSyncTimer(): void {
  if (timer) return;
  // Seed from the persisted last-run timestamp so a fresh launch doesn't
  // immediately re-sync if the last auto-sync was recent.
  const persisted = get(autoSyncLastAt);
  if (persisted) {
    const t = Date.parse(persisted);
    if (Number.isFinite(t)) lastRunMs = t;
  }
  timer = setInterval(() => { void tick(); }, CHECK_INTERVAL_MS);
}

async function tick(): Promise<void> {
  if (running) return;
  if (!get(autoSyncEnabled)) return;
  const intervalMs = get(autoSyncIntervalMin) * 60_000;
  if (Date.now() - lastRunMs < intervalMs) return;
  const enabled = get(projects).filter((p) => p.auto_sync_enabled);
  if (enabled.length === 0) return;
  running = true;
  try {
    const manualBefore = manualRuns;
    const held = new Map<number, number[]>();
    for (const p of enabled) {
      const busy = await syncQuietly(p.id);
      if (busy.length) held.set(p.id, busy);
    }
    // T-000360: a repo held by a background check was skipped. One repeat once
    // it is free, unless the user has started a sync meanwhile.
    if (held.size && await freeInTime([...new Set([...held.values()].flat())])) {
      for (const id of held.keys()) {
        if (manualRuns !== manualBefore) break;
        await syncQuietly(id);
      }
    }
    try {
      const { errors } = await finishAutomaticSync();
      if (errors.length) console.debug('Automatic sync diagnostics:', errors);
    } catch (err) {
      console.warn('Automatic sync:', err);
    }
    // From the end of the run: on a large portfolio it outlasts the interval,
    // and counting from the start left no pause at all (T-000347).
    lastRunMs = Date.now();
    await saveAutoSyncLastAt(new Date().toISOString());
    // F-000044: statuses of shared repos are settled by the sync, and it may
    // have linked a contributor's repo to a project.
    void refreshAfterSync();
  } finally {
    running = false;
  }
}

/** One project without toasts on errors; resolves to the repos it had to skip. */
async function syncQuietly(projectId: number): Promise<number[]> {
  try {
    const result = await syncProjectCore(projectId, undefined, true);
    if (result.errors.length) console.debug('Automatic sync diagnostics:', result.errors);
    // T-000207: a rule uptake or a lost hand-back marker is rare and must
    // never pass unnoticed — unlike ordinary errors, report it every time.
    toastRulesFindings({ taken: result.rules_taken, lost: result.rules_lost, superseded: [] });
    return result.busy.map((repo) => repo.id);
  } catch (err) {
    console.warn('Automatic sync:', err);
    return [];
  }
}

async function freeInTime(repos: number[]): Promise<boolean> {
  let timeout: ReturnType<typeof setTimeout> | undefined;
  const late = new Promise<boolean>((resolve) => {
    timeout = setTimeout(() => resolve(false), BUSY_WAIT_MS);
  });
  const free = waitForRepos(repos).then(() => true, (err) => {
    console.warn('Waiting for busy repositories:', err);
    return false;
  });
  const done = await Promise.race([free, late]);
  clearTimeout(timeout);
  return done;
}

// Called when a MANUAL sync happens, to reset the elapsed clock (debounce): the
// next auto-run waits a full interval after a manual sync.
export function noteManualSync(): void {
  manualRuns += 1;
  lastRunMs = Date.now();
}
