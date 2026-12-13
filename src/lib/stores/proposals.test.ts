import { get } from 'svelte/store';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { RuleProposalsSummary } from '$lib/types';
import { ruleProposalsSummary } from '$lib/api/tauri-commands/templates';
import { invalidateProposalScope, proposalsSummary, proposalsSummaryError, refreshProposalsSummary } from './proposals';

vi.mock('$lib/api/tauri-commands/templates', () => ({ ruleProposalsSummary: vi.fn() }));

const empty: RuleProposalsSummary = { pending: [], decisions: [], scan_errors: [] };
const some: RuleProposalsSummary = {
  ...empty, pending: [{ repo_id: 1, rule: 'sdh-test', login: 'helper', rev: 'version', held_reason: null }],
};
const read = vi.mocked(ruleProposalsSummary);

describe('proposal badge summary refresh', () => {
  beforeEach(() => {
    proposalsSummary.set(empty);
    proposalsSummaryError.set(null);
    read.mockReset();
  });

  it('keeps known counts on read failure and clears the separate error after recovery', async () => {
    read.mockResolvedValueOnce(some).mockRejectedValueOnce(new Error('offline')).mockResolvedValueOnce(empty);
    await refreshProposalsSummary();
    await refreshProposalsSummary();
    expect(get(proposalsSummary)).toEqual(some);
    expect(get(proposalsSummaryError)).toContain('offline');
    await refreshProposalsSummary();
    expect(get(proposalsSummary)).toEqual(empty);
    expect(get(proposalsSummaryError)).toBeNull();
  });

  it('does not let the old poll overwrite a successful refresh or show a stale error', async () => {
    let fail!: (reason: Error) => void;
    read.mockImplementationOnce(() => new Promise((_, reject) => { fail = reject; })).mockResolvedValueOnce(some);
    const poll = refreshProposalsSummary(false);
    await refreshProposalsSummary();
    fail(new Error('stale'));
    await poll;
    expect(get(proposalsSummary)).toEqual(some);
    expect(get(proposalsSummaryError)).toBeNull();
  });

  it('clears cached counts and ignores responses from an invalidated account', async () => {
    let resolve!: (value: RuleProposalsSummary) => void;
    proposalsSummary.set(some);
    read.mockImplementationOnce(() => new Promise((done) => { resolve = done; }));
    const beforeSwitch = refreshProposalsSummary();
    invalidateProposalScope();
    expect(get(proposalsSummary)).toEqual(empty);
    resolve(some);
    await beforeSwitch;
    expect(get(proposalsSummary)).toEqual(empty);
  });
});
