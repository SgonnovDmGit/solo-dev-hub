<script lang="ts">
  // T-000241: the proposal channel of one rule — the owner's decision queue and
  // the contributor's sent/withdraw surface, per shared repo.
  import { untrack } from 'svelte';
  import { tStore, tf } from '$lib/i18n';
  import type { RuleProposalView, RuleAcceptance, RuleProposalHold } from '$lib/types';
  import { proposalRevision, proposalScopeRevision, proposalsSummary, refreshProposalsSummary } from '$lib/stores/proposals';
  import {
    listRuleProposals,
    listRuleAcceptances,
    decideRuleProposal,
    refreshRuleProposalIndex,
    withdrawRuleProposal,
    resolveRuleAcceptanceConflict,
  } from '$lib/api/tauri-commands';
  import { addToast } from '$lib/stores/ui';
  import { sharedStates, githubLogin } from '$lib/stores/shared';
  import { isSharedRepo } from '$lib/utils/shared-mode';
  import { buildRuleDiff } from '$lib/utils/rule-diff';
  import { formatRuleDate } from '$lib/utils/rules';
  import { proposalEntries, matchesPendingVersion, matchesDecisionNotice, isBlockedReceipt, type ProposalFocus } from '$lib/utils/proposal-badges';
  import RuleDiff from './RuleDiff.svelte';
  import ConfirmDialog from './ConfirmDialog.svelte';

  let {
    rule,
    /** Bumped by the parent after a sync — the data may have moved. */
    generation,
    focus = null,
    onChanged,
  }: {
    rule: { rule: string; content: string | null };
    generation: number;
    focus?: ProposalFocus | null;
    /** The rule text may have changed (an accepted proposal applied) — parent reloads. */
    onChanged: () => void;
  } = $props();

  interface RepoBlock {
    repoId: number;
    owner: boolean;
    proposals: { item: RuleProposalView; hold: RuleProposalHold | null }[];
    acceptances: RuleAcceptance[];
  }

  const holdLabels = {
    no_canon: 'rules.proposals.heldNoCanon',
    no_provable_base: 'rules.proposals.heldNoBase',
    competing_proposals: 'rules.proposals.heldCompeting',
    canon_diverged: 'rules.proposals.heldDiverged',
  } as const;

  let blocks = $state<RepoBlock[]>([]);
  let loading = $state(true);
  let loadErrors = $state<string[]>([]);
  let request = 0;
  let busy = $state(false);
  let openDiff = $state<string | null>(null);
  let confirmDecision = $state<{
    repoId: number;
    rule: string;
    login: string;
    rev: string;
    action: 'accept' | 'reject';
  } | null>(null);
  const sharedRepos = $derived(
    [...$sharedStates.values()].filter((st) => isSharedRepo(st) && (st.shared_role === 'main' || st.shared_role === 'contributor'))
  );
  const login = $derived($githubLogin);
  const selection = $derived.by(() => {
    if (!focus) return null;
    const entries = proposalEntries($proposalsSummary, focus);
    return {
      pending: entries.pending.filter((p) => p.rule === rule.rule),
      decisions: entries.decisions.filter((d) => d.rule === rule.rule),
    };
  });
  // Polls with the same indexed versions/flags should not reload or flicker.
  const loadKey = $derived(JSON.stringify([
    focus, rule.rule, generation, $proposalRevision,
    selection ?? sharedRepos.map(({ repo_id, shared_role }) => [repo_id, shared_role]),
  ]));
  const viewKey = $derived(JSON.stringify([focus, rule.rule, login, $proposalScopeRevision,
    sharedRepos.map(({ repo_id, shared_role }) => [repo_id, shared_role]),
  ]));
  let lastView = '';

  async function load() {
    const current = ++request;
    const scoped = selection;
    const mode = focus;
    const name = rule.rule;
    loading = true;
    loadErrors = [];
    const repos = scoped
      ? [...new Set([...scoped.pending, ...scoped.decisions].map((item) => item.repo_id))]
        .map((repoId) => ({ repoId, owner: true }))
      : sharedRepos.map((repo) => ({ repoId: repo.repo_id, owner: repo.shared_role === 'main' }));
    const errors: string[] = [];
    const pending = new Set<number>();
    const out = await Promise.all(repos.map(async ({ repoId, owner }) => {
      const readError = (error: unknown) => {
        if (String(error) === 'proposal_index_pending') pending.add(repoId);
        else errors.push(String(error) === 'proposal_role_unverified'
          ? $tStore('rules.proposals.roleUnverified') : String(error));
        return [];
      };
      const [proposals, acceptances] = await Promise.all([
        !scoped || scoped.pending.some((p) => p.repo_id === repoId)
          ? listRuleProposals(repoId).catch(readError) : [],
        owner && (!scoped || scoped.decisions.some((d) => d.repo_id === repoId))
          ? listRuleAcceptances(repoId).catch(readError) : [],
      ]);
      return {
        repoId, owner,
        proposals: proposals.filter((p) => p.rule === name).flatMap((item) => {
          if (!scoped) return [{ item, hold: null }];
          const match = scoped.pending.find((p) => matchesPendingVersion(repoId, item, p));
          return match ? [{ item, hold: match.held_reason }] : [];
        }),
        acceptances: acceptances.filter((a) => a.rule === name && (scoped && mode
          ? scoped.decisions.some((d) => matchesDecisionNotice(mode, a, d))
          : a.status === 'conflicted' || isBlockedReceipt(a) || a.pub_state === 'overtaken'
            || (a.pub_state === 'pending' && a.status !== 'prepared'))),
      };
    }));
    if (request !== current) return;
    const previous = new Map(blocks.map((b) => [b.repoId, b]));
    blocks = out.map((b) => pending.has(b.repoId) ? previous.get(b.repoId) ?? b : b)
      .filter((b) => b.proposals.length > 0 || b.acceptances.length > 0);
    loadErrors = errors;
    loading = pending.size > 0 && blocks.length === 0;
  }

  $effect(() => {
    void loadKey;
    const key = viewKey;
    untrack(() => {
      if (key !== lastView) {
        lastView = key;
        blocks = [];
        openDiff = null;
        confirmDecision = null;
      }
      void load();
    });
  });

  function askDecision(repoId: number, p: RuleProposalView, action: 'accept' | 'reject') {
    if (!p.rev) return;
    confirmDecision = { repoId, rule: p.rule, login: p.login, rev: p.rev, action };
  }

  async function runDecision() {
    const d = confirmDecision;
    if (!d || busy) return;
    const scope = viewKey;
    busy = true;
    confirmDecision = null;
    try {
      const decision = await decideRuleProposal(d.repoId, d.rule, d.login, d.rev, d.action);
      if (viewKey !== scope) return;
      const item = blocks.find((b) => b.repoId === d.repoId)?.proposals
        .find(({ item }) => item.rev === d.rev && item.login === d.login)?.item;
      if (item) {
        item.acceptance_status = decision.status;
        item.acceptance_action = decision.action;
      }
    } catch (err) {
      if (viewKey === scope) {
        addToast($tStore(String(err) === 'proposal_changed' ? 'rules.proposals.changed' : 'rules.proposals.saveFailed'), 'error');
      }
    } finally {
      busy = false;
      void refreshProposalsSummary();
      void load();
    }
  }

  async function withdraw(repoId: number, p: RuleProposalView) {
    if (busy) return;
    busy = true;
    try {
      await withdrawRuleProposal(repoId, p.file_name);
      void refreshProposalsSummary();
      await load();
    } catch (err) {
      addToast(String(err), 'error');
    } finally {
      busy = false;
    }
  }

  async function resolveConflict(repoId: number, a: RuleAcceptance, resolution: 'apply' | 'dismiss') {
    if (busy) return;
    busy = true;
    try {
      await resolveRuleAcceptanceConflict(repoId, a.rule, a.proposer_login, a.decided_rev, resolution);
      onChanged();
    } catch (err) {
      addToast(String(err), 'error');
    } finally {
      await refreshProposalsSummary();
      await load();
      busy = false;
    }
  }
</script>

<div class="proposals">
  {#if loadErrors.length}
    <div class="load-error" role="status">
      <div>{$tStore('rules.proposals.loadError')}</div>
      {#each loadErrors as error}<div>{error}</div>{/each}
      <button type="button" class="ghost" onclick={() => refreshRuleProposalIndex()}>{$tStore('rules.retry')}</button>
    </div>
  {/if}
  {#if loading && blocks.length === 0}
    <div class="empty">{$tStore('common.loading')}</div>
  {:else if blocks.length === 0 && !loadErrors.length}
    <div class="empty">{$tStore(focus ? 'rules.proposals.noMatches' : 'rules.proposals.empty')}</div>
  {:else}
    {#each blocks as block (block.repoId)}
      {#each block.proposals as { item: p, hold } (p.file_name)}
        <div class="proposal" class:withdrawn={p.status === 'withdrawn'}>
          <div class="prow">
            <span class="who">{tf('rules.proposals.from', p.login, formatRuleDate(p.at))}</span>
            <span class="meta">{tf('rules.proposals.seq', p.seq)}</span>
            {#if p.status === 'withdrawn'}
              <span class="chip muted">{$tStore('rules.proposals.withdrawn')}</span>
            {:else if p.resolved_action === 'accept'}
              <span class="chip accepted">{tf('rules.proposals.acceptedBy', p.resolved_by ?? '')}</span>
            {:else if p.resolved_action === 'reject'}
              <span class="chip rejected">{tf('rules.proposals.rejectedBy', p.resolved_by ?? '')}</span>
            {:else if p.acceptance_status === 'superseded'}
              <span class="chip muted">{$tStore('rules.proposals.dismissed')}</span>
            {:else if p.acceptance_action === 'accept' && (p.acceptance_status === 'applied' || p.acceptance_status === 'rendered')}
              <span class="chip queued">{$tStore('rules.proposals.appliedLocally')}</span>
            {:else if p.acceptance_status && p.acceptance_status !== 'expired'}
              <span class="chip queued">{$tStore('rules.proposals.queued')}</span>
            {:else}
              <span class="chip open">{$tStore('rules.proposals.open')}</span>
            {/if}
            {#if hold}
              <span class="chip conflict">{$tStore(holdLabels[hold])}</span>
            {/if}
            {#if !block.owner}
              <span class="flags">
                {#if p.on_origin}
                  <span class="flag on">{$tStore('rules.proposals.onOrigin')}</span>
                {:else if p.on_dev}
                  <span class="flag">{$tStore('rules.proposals.queued')}</span>
                {:else}
                  <span class="flag">{$tStore('rules.proposals.notSent')}</span>
                {/if}
              </span>
            {/if}
            <span class="grow"></span>
            {#if rule.content !== null}
              <button type="button" class="ghost diff-btn" onclick={() => (openDiff = openDiff === `${block.repoId}:${p.file_name}` ? null : `${block.repoId}:${p.file_name}`)}>
                {openDiff === `${block.repoId}:${p.file_name}` ? $tStore('rules.proposals.hideDiff') : $tStore('rules.proposals.showDiff')}
              </button>
            {/if}
            {#if block.owner && p.status === 'open' && p.resolved_action === null && p.acceptance_status === null && p.rev && (p.on_dev || p.on_origin)}
              <button type="button" class="primary act" disabled={busy} onclick={() => askDecision(block.repoId, p, 'accept')}>
                {$tStore('rules.proposals.accept')}
              </button>
            {/if}
            {#if block.owner && p.status === 'open' && p.resolved_action === null && (p.acceptance_status === null || p.acceptance_status === 'superseded') && p.rev && (p.on_dev || p.on_origin)}
              <button type="button" class="ghost act" disabled={busy} onclick={() => askDecision(block.repoId, p, 'reject')}>{$tStore('rules.proposals.reject')}</button>
            {/if}
            {#if !block.owner && p.status === 'open' && p.resolved_action === null && p.login === login}
              <button type="button" class="ghost act" disabled={busy} onclick={() => withdraw(block.repoId, p)}>
                {$tStore('rules.proposals.withdraw')}
              </button>
            {/if}
          </div>
          {#if rule.content !== null && openDiff === `${block.repoId}:${p.file_name}`}
            <RuleDiff diff={buildRuleDiff(rule.content, p.text)} legend emptyText={$tStore('rules.diffEmpty')} />
          {/if}
        </div>
      {/each}
      {#each block.acceptances as a (a.proposer_login + a.decided_rev)}
        <div class="proposal" class:conflicted={a.status === 'conflicted'}>
          <div class="prow">
            <span class="who">{tf('rules.proposals.from', a.proposer_login, formatRuleDate(focus === 'auto' ? a.created_at : a.updated_at))}</span>
            {#if focus === 'auto'}
              <span class="chip muted">{$tStore('rules.proposals.autoDecision')}</span>
              <span class="chip muted">{$tStore(a.action === 'accept' ? 'rules.proposals.decisionAccepted' : 'rules.proposals.decisionRejected')}</span>
            {/if}
            {#if isBlockedReceipt(a)}
              <span class="chip conflict">{$tStore('rules.proposals.blocked')}</span>
            {:else if a.pub_state === 'pending' && (a.status === 'applied' || a.status === 'rendered')}
              <span class="chip queued">{$tStore('rules.proposals.queued')}</span>
            {:else if a.pub_state === 'overtaken'}
              <span class="chip muted">{$tStore('rules.proposals.overtaken')}</span>
            {/if}
            {#if a.status === 'conflicted'}
              <span class="chip conflict">{$tStore('rules.proposals.conflicted')}</span>
              <span class="grow"></span>
              <button type="button" class="primary act" disabled={busy} onclick={() => resolveConflict(block.repoId, a, 'apply')}>
                {$tStore('rules.proposals.conflictApply')}
              </button>
              <button type="button" class="ghost act" disabled={busy} onclick={() => resolveConflict(block.repoId, a, 'dismiss')}>
                {$tStore('rules.proposals.conflictDismiss')}
              </button>
            {/if}
          </div>
        </div>
      {/each}
    {/each}
  {/if}
</div>

{#if confirmDecision}
  <ConfirmDialog
    title={confirmDecision.action === 'accept' ? $tStore('rules.proposals.accept') : $tStore('rules.proposals.reject')}
    message={tf('rules.proposals.from', confirmDecision.login, confirmDecision.rule)}
    onConfirm={runDecision}
    onCancel={() => (confirmDecision = null)}
  />
{/if}

<style>
  .proposals { display: flex; flex-direction: column; gap: 8px; }
  .empty { font-size: 12px; color: var(--text-muted); padding: 12px 0; }
  .load-error { font-size: 12px; color: var(--danger); overflow-wrap: anywhere; }
  .proposal { border: 1px solid var(--border); border-radius: var(--radius); background: var(--surface); padding: 8px 10px; display: flex; flex-direction: column; gap: 6px; }
  .proposal.withdrawn { opacity: 0.65; }
  .proposal.conflicted { border-color: var(--danger); }
  .prow { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .who { font-size: 12px; font-weight: 600; }
  .meta { font-size: 11px; color: var(--text-muted); }
  .chip { font-size: 9px; padding: 1px 6px; border-radius: 6px; white-space: nowrap; }
  .chip.open { background: rgba(234, 179, 8, 0.15); color: rgb(234, 179, 8); }
  .chip.accepted { background: rgba(74, 222, 128, 0.15); color: #4ade80; }
  .chip.rejected { background: rgba(239, 68, 68, 0.15); color: var(--danger); }
  .chip.queued { border: 1px solid var(--accent); color: var(--accent); padding: 0 6px; }
  .chip.conflict { background: rgba(239, 68, 68, 0.15); color: var(--danger); }
  .chip.muted { border: 1px solid var(--border); color: var(--text-muted); padding: 0 6px; }
  .flags { display: flex; gap: 6px; }
  .flag { font-size: 10px; color: var(--text-muted); }
  .flag.on { color: #4ade80; }
  .grow { flex: 1; }
  .diff-btn { font-size: 11px; padding: 2px 8px; }
  .act { font-size: 11px; padding: 3px 10px; }
</style>
