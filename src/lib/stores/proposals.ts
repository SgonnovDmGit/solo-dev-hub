// Proposal badge and drill-down share the last read-only scan + decision index.
import { writable } from 'svelte/store';
import { listen } from '@tauri-apps/api/event';
import { ruleProposalsSummary } from '$lib/api/tauri-commands/templates';
import type { RuleProposalsSummary } from '$lib/types';
import { githubLogin } from './shared';

export const proposalsSummary = writable<RuleProposalsSummary>({
  pending: [],
  decisions: [],
  scan_errors: [],
});
export const proposalsSummaryError = writable<string | null>(null);
export const proposalRevision = writable(0);
export const proposalScopeRevision = writable(0);

let timer: ReturnType<typeof setInterval> | null = null;
let inflight = false;
let generation = 0;

export function invalidateProposalScope(): void {
  ++generation;
  inflight = false;
  proposalsSummary.set({ pending: [], decisions: [], scan_errors: [] });
  proposalsSummaryError.set(null);
  proposalScopeRevision.update((value) => value + 1);
}

export async function refreshProposalsSummary(force = true): Promise<void> {
  if (inflight && !force) return;
  const request = ++generation;
  inflight = true;
  try {
    const summary = await ruleProposalsSummary();
    if (request === generation) {
      proposalsSummary.set(summary);
      proposalsSummaryError.set(null);
    }
  } catch (error) {
    // Keep known entries but surface the read failure separately from the counts.
    if (request === generation) proposalsSummaryError.set(String(error) || '—');
  } finally {
    if (request === generation) inflight = false;
  }
}

/** Start the 60s poll; idempotent. Called once from the root layout. */
export function startProposalsPolling(): void {
  if (timer) return;
  void listen('rule-proposals-changed', () => {
    proposalRevision.update((value) => value + 1);
    void refreshProposalsSummary();
  }).catch(() => {});
  githubLogin.subscribe(() => {
    invalidateProposalScope();
    void refreshProposalsSummary();
  });
  timer = setInterval(() => void refreshProposalsSummary(false), 60_000);
}
