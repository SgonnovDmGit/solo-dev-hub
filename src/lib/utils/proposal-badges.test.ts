import { describe, expect, it } from 'vitest';
import { translations } from '$lib/i18n/translations';
import type { RuleAcceptance, RuleProposalView, RuleProposalsSummary } from '$lib/types';
import { matchesDecisionNotice, matchesPendingVersion, proposalAttentionReasons, proposalEntries } from './proposal-badges';

const ref = (repo_id: number, rule: string) => ({ repo_id, rule, login: 'helper', rev: `${repo_id}rev` });
const empty: RuleProposalsSummary = { pending: [], decisions: [], scan_errors: [] };
const pending: RuleProposalsSummary['pending'][number] = { ...ref(1, 'sdh-open'), held_reason: null };
const held: RuleProposalsSummary['pending'][number] = { ...ref(2, 'sdh-held'), held_reason: 'competing_proposals' };
const auto = { ...ref(3, 'sdh-auto'), recent_auto: true, blocked: false, apply_conflict: false };
const blocked = { ...ref(4, 'sdh-blocked'), recent_auto: false, blocked: true, apply_conflict: false };
const overlap = { ...ref(5, 'sdh-conflict'), recent_auto: true, blocked: true, apply_conflict: true };

describe('rule proposal badge destinations', () => {
  it('has no entries/reasons at zero and does not promote neutral counts to attention', () => {
    expect(proposalAttentionReasons(empty, null)).toEqual([]);
    expect(proposalEntries(empty, 'pending').pending).toEqual([]);
    const neutral = { ...empty, pending: [pending], decisions: [auto] };
    expect(proposalAttentionReasons(neutral, null)).toEqual([]);
    expect(proposalEntries(neutral, 'pending')).toEqual({ pending: [pending], decisions: [] });
    expect(proposalEntries(neutral, 'auto')).toEqual({ pending: [], decisions: [auto] });
  });

  it('routes open, held, blocked and failed scan/read without conflating the reasons', () => {
    const mixed = { pending: [pending, held], decisions: [auto, blocked, overlap], scan_errors: ['api: no dev catalog'] };
    expect(proposalEntries(mixed, 'pending')).toEqual({ pending: [pending, held], decisions: [] });
    expect(proposalEntries(mixed, 'auto')).toEqual({ pending: [], decisions: [auto, overlap] });
    expect(proposalEntries(mixed, 'attention')).toEqual({ pending: [held], decisions: [blocked, overlap] });
    expect(proposalAttentionReasons(mixed, null)).toEqual([
      'rules.chip.held', 'rules.chip.blocked', 'rules.chip.decisionConflict', 'rules.chip.scanError',
    ]);
    expect(proposalAttentionReasons(empty, 'invoke failed')).toEqual(['rules.chip.readError']);
    const incomplete = { ...empty, scan_errors: ['api: no dev catalog'] };
    expect(proposalEntries(incomplete, 'attention')).toEqual({ pending: [], decisions: [] });
    expect(proposalAttentionReasons(incomplete, null)).toEqual(['rules.chip.scanError']);
  });

  it('does not reveal a newer or already queued proposal as the indexed pending version', () => {
    const row: RuleProposalView = {
      file_name: 'sdh-open.helper.json', rule: pending.rule, login: pending.login, seq: 1,
      status: 'open', text: 'example', at: '2026-12-08', rev: pending.rev, on_dev: false,
      on_origin: true, local_state: null, resolved_action: null, resolved_by: null, resolved_at: null,
      acceptance_status: null, acceptance_pub_state: null, acceptance_action: null,
    };
    expect(matchesPendingVersion(1, row, pending)).toBe(true);
    expect(matchesPendingVersion(2, row, pending)).toBe(false);
    expect(matchesPendingVersion(1, { ...row, rev: 'newer' }, pending)).toBe(false);
    expect(matchesPendingVersion(1, { ...row, acceptance_status: 'prepared' }, pending)).toBe(false);
    expect(matchesPendingVersion(1, { ...row, resolved_action: 'reject' }, pending)).toBe(false);
  });

  it('matches the indexed decision and checks the live reason, including recovery', () => {
    const row: RuleAcceptance = {
      repo_id: overlap.repo_id, rule: overlap.rule, proposer_login: overlap.login, decided_rev: overlap.rev,
      action: 'accept', receipt_json: '{}', proposal_text: 'example', status: 'conflicted', pub_state: 'blocked',
      base_canon_hash: 'old', canon_hash: null, auto_decided: true, created_at: '2026-12-08', updated_at: '2026-12-08',
    };
    expect(matchesDecisionNotice('auto', row, overlap)).toBe(true);
    expect(matchesDecisionNotice('attention', row, overlap)).toBe(true);
    expect(matchesDecisionNotice('attention', { ...row, pub_state: 'published' }, overlap)).toBe(true);
    expect(matchesDecisionNotice('attention', { ...row, pub_state: 'published', status: 'rendered' }, overlap)).toBe(false);
    expect(matchesDecisionNotice('attention', { ...row, status: 'expired' }, overlap)).toBe(false);
    expect(matchesDecisionNotice('auto', { ...row, decided_rev: 'newer' }, overlap)).toBe(false);
  });

  it('names counts and distinguishes each reason from text conflicts in RU and EN', () => {
    const reasons = proposalAttentionReasons({
      pending: [held], decisions: [overlap], scan_errors: ['failed'],
    }, 'offline');
    for (const lang of ['ru', 'en'] as const) {
      const copy = translations[lang];
      expect(copy['rules.chip.pendingCount']).toContain('{0}');
      expect(copy['rules.chip.autoCount']).toContain('{0}');
      const labels = [...reasons.map((reason) => copy[reason]), copy['rules.proposals.textConflict']];
      expect(labels.every((label) => label && !label.startsWith('rules.'))).toBe(true);
      expect(new Set(labels).size).toBe(labels.length);
    }
  });
});
