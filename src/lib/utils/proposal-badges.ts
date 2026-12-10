import type { RuleAcceptance, RuleProposalView, RuleProposalsSummary } from '$lib/types';

export const proposalFocuses = ['pending', 'auto', 'attention'] as const;
export type ProposalFocus = (typeof proposalFocuses)[number];

export function isProposalFocus(value: unknown): value is ProposalFocus {
  return proposalFocuses.some((focus) => focus === value);
}

export function proposalEntries(summary: RuleProposalsSummary, focus: ProposalFocus) {
  return {
    pending: summary.pending.filter((p) => focus === 'pending' || (focus === 'attention' && p.held_reason !== null)),
    decisions: summary.decisions.filter((d) => focus === 'auto' ? d.recent_auto : focus === 'attention' && (d.blocked || d.apply_conflict)),
  };
}

export function matchesPendingVersion(
  repoId: number, proposal: RuleProposalView, target: RuleProposalsSummary['pending'][number]
) {
  return target.repo_id === repoId && target.rule === proposal.rule && target.login === proposal.login
    && target.rev === proposal.rev && proposal.status === 'open' && !proposal.resolved_action && !proposal.acceptance_status;
}

export function isBlockedReceipt(decision: RuleAcceptance) {
  return decision.pub_state === 'blocked' && decision.status !== 'expired';
}

export function matchesDecisionNotice(
  focus: ProposalFocus, decision: RuleAcceptance, target: RuleProposalsSummary['decisions'][number]
) {
  return target.repo_id === decision.repo_id && target.rule === decision.rule
    && target.login === decision.proposer_login && target.rev === decision.decided_rev
    && (focus === 'auto' ? target.recent_auto && decision.auto_decided
      : focus === 'attention' && ((target.blocked && isBlockedReceipt(decision))
        || (target.apply_conflict && decision.status === 'conflicted')));
}

export function proposalAttentionReasons(summary: RuleProposalsSummary, readError: string | null) {
  return [
    ...(summary.pending.some((p) => p.held_reason !== null) ? ['rules.chip.held' as const] : []),
    ...(summary.decisions.some((d) => d.blocked) ? ['rules.chip.blocked' as const] : []),
    ...(summary.decisions.some((d) => d.apply_conflict) ? ['rules.chip.decisionConflict' as const] : []),
    ...(summary.scan_errors.length ? ['rules.chip.scanError' as const] : []),
    ...(readError !== null ? ['rules.chip.readError' as const] : []),
  ];
}
