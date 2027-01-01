<script lang="ts">
  // F-000044 / T-000223 (frame 2B): the "Участники" tab of a shared repo —
  // owner, participants with their number bands, and join requests. The owner's
  // install can approve a request; a contributor sees the same table read-only.
  import { tStore, locale } from '$lib/i18n';
  import type { ParticipantRow } from '$lib/utils/shared-mode';
  import { formatRelativeTime, nowTick } from '$lib/utils/time-format';
  import type { ChronologyStatus, ParticipantActivity } from '$lib/types';
  import { fillParams } from '$lib/utils/shared-mode';
  import MemberDialog from './MemberDialog.svelte';

  interface Props {
    repoId: number;
    rows: ParticipantRow[];
    loading?: boolean;
    readFailed?: boolean;
    /** Offer "Подтвердить" (the owner's install). */
    isOwnerInstall: boolean;
    /** Login of the request being approved right now. */
    approving: string | null;
    onApprove: (login: string) => void;
    /** Last push + app version per login, keyed by lower-cased login (owner's install only). */
    activity?: Map<string, Omit<ParticipantActivity, 'login'>>;
    chronology?: ChronologyStatus | null;
    /** The owner moved or removed a participant. */
    onMembersChanged?: () => void;
  }

  let {
    repoId,
    rows,
    loading = false,
    readFailed = false,
    isOwnerInstall,
    approving,
    onApprove,
    activity = new Map(),
    chronology = null,
    onMembersChanged = () => {},
  }: Props = $props();

  let member = $state<{ login: string; branch: string; mode: 'branch' | 'remove' } | null>(null);
  const devBranch = $derived(rows.find((row) => row.kind === 'owner')?.branch ?? 'dev');
  const canChange = (row: ParticipantRow): boolean => isOwnerInstall && row.kind === 'participant';
  const branchMissing = (row: ParticipantRow): boolean =>
    activity.get(row.login.trim().toLowerCase())?.branch_missing ?? false;

  // The column is the owner's view: a contributor's install has no such data.
  const lastPush = (row: ParticipantRow): string | null =>
    activity.get(row.login.trim().toLowerCase())?.last_at ?? null;

  // T-000190: the version a login last published on the dev branch; shown for
  // every row kind — the owner and a pending helper publish theirs too.
  const appVersion = (row: ParticipantRow): string | null =>
    activity.get(row.login.trim().toLowerCase())?.app_version ?? null;

  // T-000348: a long history is checked in portions; anything else in `detail`
  // is the reason the check stopped.
  const progress = $derived(/checked (\d+) of (\d+) commits/.exec(chronology?.detail ?? ''));

  function roleKey(kind: ParticipantRow['kind']): string {
    return kind === 'owner' ? 'shared.roleOwner' : kind === 'participant' ? 'shared.roleParticipant' : 'shared.roleRequest';
  }
</script>

<div class="participants">
  {#if chronology}
    <div class="chrono" class:chrono-active={chronology.state === 'verified'} role="status">
      <div class="chrono-line">
        {$tStore(`shared.chrono.${chronology.state}`)}
        {#if chronology.state !== 'verified'} — {$tStore(`shared.chrono.phase.${chronology.phase}`)}{/if}
      </div>
      {#if chronology.state !== 'verified' && progress}
        <div class="chrono-detail">
          {$tStore('shared.chrono.progress').replace('{0}', progress[1]).replace('{1}', progress[2])}
        </div>
      {:else if chronology.state !== 'verified' && chronology.detail}
        <div class="chrono-detail">{$tStore('shared.chrono.reason')}: {chronology.detail}</div>
      {/if}
    </div>
  {/if}
  {#if rows.length === 0 && loading}
    <div class="empty" role="status">{$tStore('shared.participantsLoading')}</div>
  {:else if rows.length === 0 && !readFailed}
    <div class="empty">{$tStore('shared.participantsEmpty' as any)}</div>
  {:else if rows.length > 0}
    <table>
      <thead>
        <tr>
          <th>{$tStore('shared.colLogin' as any)}</th>
          <th>{$tStore('shared.colBranch' as any)}</th>
          <th>{$tStore('shared.colNumbers' as any)}</th>
          <th>{$tStore('shared.colRole' as any)}</th>
          {#if isOwnerInstall}
            <th title={$tStore('shared.colLastPushHint' as any)}>{$tStore('shared.colLastPush' as any)}</th>
            <th title={$tStore('shared.colVersionHint' as any)}>{$tStore('shared.colVersion' as any)}</th>
          {/if}
          <th class="action-col"></th>
        </tr>
      </thead>
      <tbody>
        {#each rows as row (row.kind + ':' + row.login)}
          <tr class:request={row.kind === 'request'}>
            <td class="login">
              {row.login}{#if row.isMe}{' '}<span class="you">{$tStore('shared.you' as any)}</span>{/if}
            </td>
            <td>
              <span class="mono">{row.branch}</span>
              {#if branchMissing(row)}
                <div class="missing">{fillParams($tStore('shared.member.branchMissing'), [row.branch])}</div>
              {/if}
            </td>
            <td class="mono">
              {#if row.kind === 'owner' && row.ownerCeiling !== null}
                {$tStore('shared.bandUpTo' as any).replace('{0}', String(row.ownerCeiling))}
              {:else if row.band}
                {row.band}
              {:else}
                {$tStore('shared.bandNone' as any)}
              {/if}
            </td>
            <td><span class="role-badge {row.kind}">{$tStore(roleKey(row.kind) as any)}</span></td>
            {#if isOwnerInstall}
              {@const at = lastPush(row)}
              {@const ver = appVersion(row)}
              <td class="last-push" title={at ? new Date(at).toLocaleString() : ''}>
                {#if at}
                  {formatRelativeTime(at, $nowTick, $locale === 'en' ? 'en' : 'ru')}
                {:else}
                  {$tStore('shared.bandNone' as any)}
                {/if}
              </td>
              <td class="app-version mono">
                {#if ver}
                  {ver}
                {:else}
                  {$tStore('shared.versionUnknown' as any)}
                {/if}
              </td>
            {/if}
            <td class="action-col">
              {#if row.publicationPending}
                <span role="status">{$tStore('shared.approvalPublishing')}</span>
              {:else if row.canApprove && isOwnerInstall}
                <button
                  type="button"
                  class="approve"
                  onclick={() => onApprove(row.login)}
                  disabled={approving !== null}
                  title={$tStore('shared.approveHint' as any)}
                >{$tStore('shared.approve' as any)}</button>
              {:else if canChange(row)}
                <button type="button" class="approve" onclick={() => (member = { ...row, mode: 'branch' })}
                >{$tStore('shared.member.branch')}</button>
                <button type="button" class="approve remove" onclick={() => (member = { ...row, mode: 'remove' })}
                >{$tStore('shared.member.remove')}</button>
              {/if}
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
    {#if !isOwnerInstall}
      <p class="note">{$tStore('shared.participantsReadOnly' as any)}</p>
    {/if}
  {/if}
</div>
{#if member}
  <MemberDialog
    {repoId}
    login={member.login}
    branch={member.branch}
    {devBranch}
    mode={member.mode}
    onDone={() => { member = null; onMembersChanged(); }}
    onClose={() => (member = null)}
  />
{/if}

<style>
  .participants {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 12px 24px;
  }

  table {
    width: 100%;
    border-collapse: collapse;
    font-size: 13px;
  }

  th {
    text-align: left;
    font-size: 11px;
    font-weight: 600;
    color: var(--text-muted);
    padding: 6px 10px;
    border-bottom: 1px solid var(--border);
  }

  td {
    padding: 7px 10px;
    border-bottom: 1px solid var(--border);
    color: var(--text);
  }

  tr.request td {
    background: color-mix(in srgb, var(--toast-warning) 8%, transparent);
  }

  .login {
    font-weight: 600;
  }

  .you {
    font-weight: 400;
    color: var(--text-muted);
  }

  .mono {
    font-family: monospace;
    font-size: 12px;
  }

  .last-push {
    white-space: nowrap;
    color: var(--text-muted);
  }

  .app-version {
    white-space: nowrap;
    color: var(--text-muted);
  }

  .action-col {
    width: 1%;
    white-space: nowrap;
    text-align: right;
  }

  .role-badge {
    font-size: 11px;
    padding: 1px 8px;
    border-radius: 10px;
    border: 1px solid var(--border);
    color: var(--text-muted);
  }

  .role-badge.owner {
    color: var(--accent);
    border-color: var(--accent);
  }

  .role-badge.request {
    color: var(--toast-warning);
    border-color: var(--toast-warning);
  }

  .approve {
    font-size: 11px;
    padding: 2px 12px;
    border-radius: 4px;
    border: 1px solid var(--accent);
    background: transparent;
    color: var(--accent);
    cursor: pointer;
  }

  .remove {
    border-color: var(--danger);
    color: var(--danger);
  }

  .remove:hover:not(:disabled) {
    background: var(--danger);
  }

  .missing {
    font-size: 12px;
    color: var(--toast-warning);
  }

  .approve:hover:not(:disabled) {
    background: var(--accent);
    color: white;
  }

  .approve:disabled {
    opacity: 0.5;
    cursor: wait;
  }

  .chrono {
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 10px 14px;
    margin-bottom: 14px;
    font-size: 13px;
  }

  .chrono-active {
    border-color: var(--accent);
  }

  .chrono-active .chrono-line {
    color: var(--accent);
  }

  .chrono-detail {
    margin-top: 6px;
    font-size: 12px;
    color: var(--text-muted);
    overflow-wrap: anywhere;
    user-select: text;
  }

  .chrono-line {
    font-weight: 600;
  }

  .empty {
    padding: 16px;
    text-align: center;
    color: var(--text-muted);
    font-size: 13px;
    border: 1px dashed var(--border);
    border-radius: 6px;
  }

  .note {
    margin: 10px 0 0;
    font-size: 12px;
    color: var(--text-muted);
  }
</style>
