<script lang="ts">
  // T-000358: the owner gives a participant another branch or removes them.
  import { onMount } from 'svelte';
  import { tStore } from '$lib/i18n';
  import { addToast } from '$lib/stores/ui';
  import { sharedErrorText } from '$lib/utils/sync-issues';
  import { sharedMemberOptions, changeSharedMember } from '$lib/api/tauri-commands';
  import { fillParams } from '$lib/utils/shared-mode';
  import type { MemberOptions } from '$lib/types';

  interface Props {
    repoId: number;
    login: string;
    branch: string;
    /** The owner's branch: what has to be merged into an unsuitable one. */
    devBranch: string;
    mode: 'branch' | 'remove';
    onDone: () => void;
    onClose: () => void;
  }

  let { repoId, login, branch, devBranch, mode, onDone, onClose }: Props = $props();

  let options = $state<MemberOptions | null>(null);
  let error = $state<string | null>(null);
  let chosen = $state<string | null>(null);
  let busy = $state(false);

  onMount(async () => {
    try {
      options = await sharedMemberOptions(repoId, login);
    } catch (err) {
      error = sharedErrorText(err);
    }
  });

  const outdated = $derived(mode === 'remove' ? (options?.outdated ?? []) : []);
  const ready = $derived(options !== null && !busy && (mode === 'remove' ? outdated.length === 0 : chosen !== null));

  async function apply() {
    if (!ready) return;
    busy = true;
    try {
      await changeSharedMember(repoId, login, mode === 'branch' ? chosen : null);
      const done = mode === 'branch' ? 'shared.member.moved' : 'shared.member.removed';
      addToast(fillParams($tStore(done), [login, chosen ?? '']), 'success');
      onDone();
    } catch (err) {
      error = sharedErrorText(err);
    } finally {
      busy = false;
    }
  }

  function onKey(e: KeyboardEvent) {
    if (e.key === 'Escape' && !busy) onClose();
  }
</script>

<svelte:window onkeydown={onKey} />

<div class="overlay" role="presentation">
  <div class="dialog" role="dialog" aria-modal="true" aria-labelledby="member-title" tabindex="-1">
    <h3 id="member-title">
      {fillParams($tStore(mode === 'branch' ? 'shared.member.branchTitle' : 'shared.member.removeTitle'), [login])}
    </h3>
    {#if mode === 'branch'}
      <p>{fillParams($tStore('shared.member.branchNow'), [branch])}</p>
      {#if options && options.branches.length === 0}
        <p>{$tStore('shared.member.noBranches')}</p>
      {:else if options}
        <div class="branches" role="radiogroup" aria-label={$tStore('shared.colBranch')}>
          {#each options.branches as option (option.name)}
            <label class:unready={!option.ready}>
              <input type="radio" name="member-branch" value={option.name} bind:group={chosen} disabled={!option.ready || busy} />
              <span class="name">{option.name}</span>
              {#if !option.ready}<span class="why">{fillParams($tStore('shared.member.notReady'), [devBranch])}</span>{/if}
            </label>
          {/each}
        </div>
      {/if}
    {:else}
      <p>{fillParams($tStore('shared.member.removeBody'), [login])}</p>
      {#if options && options.unmerged > 0}
        <p class="warn">{fillParams($tStore('shared.member.unmerged'), [String(options.unmerged), devBranch])}</p>
      {/if}
      {#if outdated.length > 0}
        <p class="warn">{fillParams($tStore('shared.member.outdated'), [outdated.join(', ')])}</p>
      {/if}
    {/if}
    {#if !options && !error}<p role="status">{$tStore('shared.member.loading')}</p>{/if}
    {#if error}<p class="error" role="alert">{fillParams($tStore('shared.member.failed'), [error])}</p>{/if}
    <div class="actions">
      <button type="button" onclick={onClose} disabled={busy}>{$tStore('dialog.cancel')}</button>
      <button type="button" class:danger={mode === 'remove'} onclick={apply} disabled={!ready}>
        {$tStore(mode === 'branch' ? 'shared.member.branchApply' : 'shared.member.remove')}
      </button>
    </div>
  </div>
</div>

<style>
  .overlay {
    position: fixed;
    inset: 0;
    background-color: rgba(0, 0, 0, 0.6);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 10000;
  }

  .dialog {
    background-color: var(--surface);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 24px;
    width: 500px;
    max-width: calc(100vw - 48px);
  }

  h3 {
    font-size: 15px;
    font-weight: 600;
    margin-bottom: 10px;
  }

  p {
    font-size: 13px;
    color: var(--text-muted);
    margin-bottom: 12px;
    line-height: 1.5;
  }

  .warn {
    color: var(--toast-warning);
  }

  .error {
    color: var(--danger);
    overflow-wrap: anywhere;
  }

  .branches {
    max-height: 260px;
    overflow-y: auto;
    border: 1px solid var(--border);
    border-radius: 4px;
    margin-bottom: 12px;
  }

  label {
    display: flex;
    align-items: baseline;
    gap: 8px;
    padding: 6px 10px;
    margin: 0;
    font-size: 13px;
    font-weight: 400;
    letter-spacing: normal;
    text-transform: none;
  }

  .name {
    font-family: monospace;
    overflow-wrap: anywhere;
  }

  .unready .name,
  .why {
    color: var(--text-muted);
  }

  .why {
    font-size: 12px;
  }

  .actions {
    display: flex;
    gap: 8px;
    justify-content: flex-end;
  }
</style>
