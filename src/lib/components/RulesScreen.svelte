<script lang="ts">
  import { onMount, untrack } from 'svelte';
  import { get } from 'svelte/store';
  import { getVersion } from '@tauri-apps/api/app';
  import { listen } from '@tauri-apps/api/event';
  import { currentScreen, addToast, type ScreenState } from '$lib/stores/ui';
  import { proposalsSummary, proposalsSummaryError, refreshProposalsSummary } from '$lib/stores/proposals';
  import { aiRulesLastSyncAt } from '$lib/stores/settings';
  import { tStore } from '$lib/i18n';
  import {
    listRules,
    listRuleEvents,
    saveTemplateFile,
    resetTemplateFile,
    resolveRuleConflict,
  } from '$lib/api/tauri-commands';
  import type { RuleEvent, RulesOverview } from '$lib/types';
  import { formatRelativeTime, nowTick } from '$lib/utils/time-format';
  import { GLOBAL_SECTION_FILE } from '$lib/utils/rules';
  import { ruleSummary } from '$lib/utils/rules-view';
  import { reportRuleOutcome, syncRulesFromApp } from '$lib/utils/rules-actions';
  import { isProposalFocus, proposalEntries, type ProposalFocus } from '$lib/utils/proposal-badges';
  import ConfirmDialog from './ConfirmDialog.svelte';
  import RuleList, { type RuleFilter } from './RuleList.svelte';
  import RuleDetail from './RuleDetail.svelte';
  import RuleProposals from './RuleProposals.svelte';

  const LANGUAGE_KEY = '_global';

  let overview = $state<RulesOverview | null>(null);
  let selectedRule = $state<string | null>(null);
  let filter = $state<RuleFilter>('all');
  let edited = $state('');
  let events = $state<RuleEvent[]>([]);
  let version = $state('');
  // The first read of the overview failed — show it with a retry, not "Loading…" forever.
  let loadError = $state<string | null>(null);
  let busy = $state(false);
  let syncing = $state(false);
  let conflictGeneration = $state(0);
  let proposalFocus = $state<ProposalFocus | null>(null);
  let proposalVisit = $state(0);
  let seenProposalRequest: ScreenState | undefined;
  // An action waiting for the "leave without saving?" answer.
  let pendingLeave = $state<(() => void) | null>(null);

  const selected = $derived(overview?.rules.find((r) => r.rule === selectedRule) ?? null);
  const matchingNames = $derived.by(() => {
    if (!proposalFocus) return new Set<string>();
    const { pending, decisions } = proposalEntries($proposalsSummary, proposalFocus);
    return new Set([...pending, ...decisions].map((entry) => entry.rule));
  });
  const visibleRules = $derived((overview?.rules ?? []).filter((rule) => !proposalFocus || matchingNames.has(rule.rule)));
  const unavailableRules = $derived(
    [...matchingNames].filter((name) => !overview?.rules.some((rule) => rule.rule === name)).sort()
  );
  const scopeTitle = $derived(proposalFocus === 'pending' ? $tStore('rules.chip.pendingHint')
    : proposalFocus === 'auto' ? $tStore('rules.chip.autoHint') : $tStore('rules.chip.attention'));
  const dirty = $derived(selected !== null && !selected.conflict && edited !== selected.content);
  const syncBlocked = $derived(dirty && selected?.file_name === GLOBAL_SECTION_FILE);
  const lastSync = $derived(
    $aiRulesLastSyncAt
      ? $tStore('settings.aiRulesLastSync').replace('{time}', formatRelativeTime($aiRulesLastSyncAt, $nowTick))
      : $tStore('settings.aiRulesNeverSynced')
  );

  async function loadEvents(rule: string) {
    try {
      const list = await listRuleEvents(rule);
      if (rule === selectedRule) events = list;
    } catch (err) {
      addToast(String(err), 'error');
    }
  }

  /** Re-read the overview. An unsaved edit survives unless `resetEdit` is set. */
  async function reload(resetEdit = false, quiet = false) {
    try {
      const ov = await listRules();
      const wasDirty = dirty;
      overview = ov;
      const next = ov.rules.find((r) => r.rule === selectedRule);
      if (!next) {
        const first = ov.rules[0] ?? null;
        selectedRule = first?.rule ?? null;
        edited = first?.content ?? '';
        events = [];
      } else if (resetEdit || !wasDirty) {
        edited = next.content;
      }
      if (selectedRule && !quiet) await loadEvents(selectedRule);
    } catch (err) {
      if (!quiet) addToast(String(err), 'error');
    }
  }

  function select(rule: string | null) {
    selectedRule = rule;
    edited = overview?.rules.find((r) => r.rule === rule)?.content ?? '';
    events = [];
    if (rule && overview?.rules.some((entry) => entry.rule === rule)) void loadEvents(rule);
  }

  /** Run `action` now, or after the owner confirms dropping an unsaved edit. */
  function guard(action: () => void) {
    if (dirty) pendingLeave = action;
    else action();
  }

  function requestSelect(rule: string) {
    if (rule === selectedRule) return;
    guard(() => select(rule));
  }

  // Consume navigation even when Rules is already mounted; a poll is not a
  // navigation event and must not reset the user's selection or editor.
  $effect(() => {
    const request = $currentScreen;
    const focus = request.params?.proposalFocus;
    if (!overview || request === seenProposalRequest || !isProposalFocus(focus)) return;
    seenProposalRequest = request;
    untrack(() => guard(() => {
      proposalFocus = focus;
      filter = 'all';
      select(visibleRules[0]?.rule ?? unavailableRules[0] ?? null);
      proposalVisit++;
    }));
  });

  $effect(() => {
    if (!overview || !proposalFocus || dirty || (selectedRule && matchingNames.has(selectedRule))) return;
    const next = visibleRules[0]?.rule ?? unavailableRules[0] ?? null;
    if (next !== selectedRule) untrack(() => select(next));
  });

  function showAllRules() {
    proposalFocus = null;
    if (!selected) select(overview?.rules[0]?.rule ?? null);
  }

  function back() {
    guard(() => currentScreen.set({ name: 'settings' }));
  }

  function confirmLeave() {
    const action = pendingLeave;
    pendingLeave = null;
    action?.();
  }

  async function save() {
    if (!selected || busy) return;
    busy = true;
    try {
      const outcome = await saveTemplateFile(LANGUAGE_KEY, selected.file_name, edited);
      reportRuleOutcome(outcome, 'toast.templateSaved');
      await reload(true);
    } catch (err) {
      addToast(String(err), 'error');
    } finally {
      busy = false;
    }
  }

  async function reset() {
    if (!selected || busy) return;
    busy = true;
    try {
      const outcome = await resetTemplateFile(LANGUAGE_KEY, selected.file_name);
      reportRuleOutcome(outcome, 'toast.templateReset');
      await reload(true);
    } catch (err) {
      addToast(String(err), 'error');
    } finally {
      busy = false;
    }
  }

  async function resolve(accept: string | null) {
    if (!selected || busy) return;
    busy = true;
    try {
      const outcome = await resolveRuleConflict(selected.rule, accept);
      reportRuleOutcome(outcome);
    } catch (err) {
      const text = String(err);
      if (text.includes('rule_conflict_side_gone')) {
        addToast($tStore('rules.sideGone'), 'info');
      } else if (text.includes('rule_conflict_gone')) {
        addToast($tStore('rules.conflictGone'), 'info');
      } else {
        addToast(text, 'error');
      }
    } finally {
      // Either way the screen re-reads: the conflict may be closed or its sides changed.
      conflictGeneration++;
      await reload(true);
      busy = false;
    }
  }

  async function sync() {
    if (syncing || syncBlocked) return;
    syncing = true;
    try {
      if (await syncRulesFromApp()) {
        // The proposals listing lives off the shared repos' state — re-read too.
        conflictGeneration++;
        await reload();
      }
    } finally {
      syncing = false;
    }
  }

  onMount(async () => {
    try {
      version = await getVersion();
    } catch (err) {
      console.warn('getVersion failed', err);
    }
    await loadInitial();
  });

  onMount(() => {
    const unlisten = listen('proposal-canon-applied', () => {
      if (overview) void reload(false, true);
    }).catch(() => undefined);
    return () => { void unlisten.then((stop) => stop?.()); };
  });

  // One-shot snapshot of the requested rule — not reactive state.
  const wantedRule = untrack(() => get(currentScreen).params?.rule);

  async function loadInitial() {
    loadError = null;
    try {
      const ov = await listRules();
      overview = ov;
      const initial = ov.rules.find((r) => r.rule === wantedRule) ?? ov.rules[0] ?? null;
      if (initial) select(initial.rule);
    } catch (err) {
      loadError = String(err);
    }
  }
</script>

<div class="rules-screen">
  <div class="header">
    <button class="ghost back-btn" onclick={back} type="button">
      {$tStore('settings.back')}
    </button>
    <h2>{$tStore('rules.title')}</h2>
    {#if overview}
      <span class="summary">{ruleSummary(overview)}</span>
    {/if}
    <div class="header-actions">
      <span class="sync-status">{lastSync}</span>
      <button
        class="sync-btn"
        onclick={sync}
        disabled={syncBlocked || syncing}
        title={syncBlocked ? $tStore('settings.aiRulesSyncTooltipDirty') : undefined}
        type="button"
      >
        {syncing ? '...' : $tStore('settings.aiRulesSync')}
      </button>
    </div>
  </div>

  {#if loadError}
    <div class="loading error">
      <div>{loadError}</div>
      <button type="button" onclick={loadInitial}>{$tStore('rules.retry')}</button>
    </div>
  {:else if !overview}
    <div class="loading">{$tStore('common.loading')}</div>
  {:else}
    {#if proposalFocus}
      <div class="proposal-scope">
        <strong>{scopeTitle}</strong>
        <button type="button" class="ghost" onclick={showAllRules}>{$tStore('rules.proposals.allRules')}</button>
      </div>
      {#if proposalFocus && ($proposalsSummary.scan_errors.length || $proposalsSummaryError !== null)}
        <div class="scan-errors" role="status">
          {#if $proposalsSummaryError !== null}
            <div>{$tStore('rules.chip.readError')}: {$proposalsSummaryError}</div>
          {/if}
          {#if $proposalsSummary.scan_errors.length}
            <div>{$tStore('rules.chip.scanError')}</div>
            <ul>
              {#each $proposalsSummary.scan_errors as error}
                <li>{error}</li>
              {/each}
            </ul>
          {/if}
          <button type="button" class="ghost" onclick={() => refreshProposalsSummary()}>{$tStore('rules.retry')}</button>
        </div>
      {/if}
    {/if}
    <div class="body">
      <RuleList rules={visibleRules} proposalOnlyRules={unavailableRules} selected={selectedRule} bind:filter onSelect={requestSelect} />
      <div class="right">
        {#if selected}
          {#key selected.rule}
            <RuleDetail
              rule={selected}
              repos={overview.repos}
              {version}
              {events}
              bind:edited
              {dirty}
              {busy}
              {conflictGeneration}
              {proposalFocus}
              {proposalVisit}
              onSave={save}
              onReset={reset}
              onResolve={resolve}
              onChanged={() => reload(true)}
            />
          {/key}
        {:else if proposalFocus && selectedRule && matchingNames.has(selectedRule)}
          <div class="proposal-only">
            <h3>{selectedRule}</h3>
            {#key selectedRule}
              <RuleProposals rule={{ rule: selectedRule, content: null }} generation={conflictGeneration} focus={proposalFocus} onChanged={() => reload(true)} />
            {/key}
          </div>
        {:else if proposalFocus && !($proposalsSummary.scan_errors.length || $proposalsSummaryError !== null)}
          <div class="loading">{$tStore('rules.proposals.noMatches')}</div>
        {/if}
      </div>
    </div>
  {/if}
</div>

{#if pendingLeave}
  <ConfirmDialog
    title={$tStore('rules.title')}
    message={$tStore('rules.unsavedConfirm')}
    onConfirm={confirmLeave}
    onCancel={() => (pendingLeave = null)}
  />
{/if}

<style>
  .rules-screen { height: 100%; display: flex; flex-direction: column; overflow: hidden; }
  .header { flex-shrink: 0; padding: 12px 24px; border-bottom: 1px solid var(--border); display: flex; align-items: center; gap: 16px; }
  .back-btn { font-size: 12px; padding: 3px 8px; color: var(--text-muted); }
  .back-btn:hover { color: var(--accent); }
  h2 { font-size: 18px; font-weight: 700; margin: 0; }
  .summary { font-size: 12px; color: var(--text-muted); min-width: 0; }
  .header-actions { margin-left: auto; display: flex; align-items: center; gap: 12px; flex-shrink: 0; }
  .sync-status { font-size: 11px; color: var(--text-muted); font-style: italic; }
  .sync-btn { font-size: 12px; padding: 5px 14px; border-radius: 4px; border: 1px solid var(--accent); background: transparent; color: var(--accent); cursor: pointer; }
  .sync-btn:not(:disabled):hover { background: var(--accent); color: white; }
  .sync-btn:disabled { opacity: 0.5; cursor: not-allowed; }
  .body { flex: 1; min-height: 0; display: grid; grid-template-columns: 270px 1fr; overflow: hidden; }
  /* Grid child: the detail inside is a flex column that must be able to shrink. */
  .right { display: flex; flex-direction: column; min-width: 0; min-height: 0; overflow: hidden; }
  .right > :global(.detail) { flex: 1; }
  .proposal-scope { padding: 4px 24px; border-bottom: 1px solid var(--border); display: flex; gap: 12px; align-items: center; font-size: 12px; }
  .scan-errors { padding: 8px 24px; max-height: 30%; overflow: auto; overflow-wrap: anywhere; color: var(--danger); font-size: 12px; }
  .scan-errors ul { margin: 4px 0; }
  .proposal-only { padding: 12px; overflow: auto; }
  .loading { padding: 40px; color: var(--text-muted); text-align: center; }
  .loading.error { color: var(--danger); display: flex; flex-direction: column; align-items: center; gap: 12px; overflow-wrap: anywhere; }
</style>
