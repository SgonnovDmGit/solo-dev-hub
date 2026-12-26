<script lang="ts">
  import { singleLoad, type SingleLoad } from '$lib/utils/single-load';
  import { tStore } from '$lib/i18n';
  import { addToast } from '$lib/stores/ui';
  import {
    approveRemoteReq, listRemoteReq, prepareRemoteReq, remoteReqReviewStatus, revokeRemoteReq,
    type RemoteReqReview, type RemoteReqReviewStatus, type RemoteReqRoute,
  } from '$lib/api/tauri-commands/remote-req';
  import { refreshTopologyEvidence } from '$lib/stores/topology-evidence';
  import { runProjectSync } from '$lib/sync-run';
  import { sharedErrorText } from '$lib/utils/sync-issues';

  let { projectId, projectType, microservices }: {
    projectId: number;
    projectType: string;
    microservices: { id: number; name: string }[];
  } = $props();
  let peer = $state<number | undefined>();
  let pasted = $state('');
  let issued = $state('');
  let review = $state<RemoteReqReview | null>(null);
  let reviewParent = $state(false);
  let evidence = $state<RemoteReqReviewStatus | null>(null);
  let routes = $state<RemoteReqRoute[]>([]);
  let publicConsent = $state(false);
  let busy = $state(false);
  let error = $state('');
  let sequence = 0;

  let loader: SingleLoad | null = null;
  const loaderFor = (id: number) => singleLoad(async () => {
    try {
      const result = await listRemoteReq(id);
      if (id === projectId) routes = result.filter(route => !route.participant);
    } catch (e) {
      if (id === projectId) error = String(e);
    }
  });
  const load = async () => loader?.load();

  $effect(() => {
    const id = projectId;
    sequence++;
    peer = undefined;
    pasted = '';
    issued = '';
    review = null;
    evidence = null;
    error = '';
    busy = false;
    routes = [];
    const current = loader = loaderFor(id);
    void current.load();
    const timer = setInterval(() => void current.poll(), 5000);
    return () => clearInterval(timer);
  });

  async function prepare(parent: boolean) {
    const id = projectId;
    const attempt = ++sequence;
    reviewParent = parent;
    busy = true;
    error = '';
    issued = '';
    publicConsent = false;
    review = null;
    evidence = null;
    try {
      const next = await prepareRemoteReq(parent ? { projectId: id, microserviceProjectId: peer } : { projectId: id, link: pasted });
      if (attempt !== sequence) return;
      review = next;
      await refreshTopologyEvidence();
      if (attempt !== sequence) return;
      const state = await remoteReqReviewStatus(next.request_id);
      if (attempt === sequence) evidence = state;
    } catch (e) {
      if (attempt === sequence) error = sharedErrorText(e);
    } finally {
      if (attempt === sequence) busy = false;
    }
  }

  async function approve() {
    if (!review || evidence?.status !== 'ready') return;
    const id = projectId;
    const attempt = sequence;
    busy = true;
    error = '';
    try {
      const link = await approveRemoteReq(review.request_id, publicConsent);
      if (attempt !== sequence) return;
      issued = link ?? '';
      review = null;
      await runProjectSync(id);
      if (attempt === sequence) await load();
    } catch (e) {
      if (attempt === sequence) error = sharedErrorText(e);
    } finally {
      if (attempt === sequence) busy = false;
    }
  }

  async function retry(route?: RemoteReqRoute) {
    const id = projectId;
    busy = true;
    error = '';
    try {
      if (route) await revokeRemoteReq(id, route.id);
      await refreshTopologyEvidence();
      await runProjectSync(id);
      await load();
    } catch (e) {
      if (id === projectId) error = String(e);
    } finally {
      if (id === projectId) busy = false;
    }
  }

  async function copy() {
    try {
      await navigator.clipboard.writeText(issued);
      addToast($tStore('project.remoteReqCopied'), 'success');
    } catch (e) { error = String(e); }
  }
</script>

{#if microservices.length || projectType === 'microservice' || routes.length}
  <section aria-label={$tStore('project.remoteReq')}>
    <h3>{$tStore('project.remoteReq')}</h3>
    {#if microservices.length}
      <div class="controls">
        <select bind:value={peer} aria-label={$tStore('project.remoteReqPeer')}>
          <option value={undefined}>{$tStore('project.remoteReqPeer')}</option>
          {#each microservices as ms (ms.id)}<option value={ms.id}>{ms.name}</option>{/each}
        </select>
        <button disabled={busy || peer === undefined} onclick={() => prepare(true)}>{$tStore('project.remoteReqIssue')}</button>
      </div>
    {/if}
    {#if projectType === 'microservice'}
      <div class="controls">
        <input bind:value={pasted} maxlength="2060" placeholder={$tStore('project.remoteReqLink')} aria-label={$tStore('project.remoteReqLink')} />
        <button disabled={busy || !pasted.trim()} onclick={() => prepare(false)}>{$tStore('project.remoteReqReview')}</button>
      </div>
    {/if}
    {#if review}
      <div class="review">
        <strong>{review.server} ↔ {review.microservice}</strong>
        <div>{review.anchor} · {review.writer}</div>
        <div>{$tStore('project.remoteReqAudience')}</div>
        {#if evidence?.status === 'ready'}
          {#if evidence.writer_visibility === 'public'}
            <label><input type="checkbox" bind:checked={publicConsent} /> {$tStore('project.remoteReqPublicMetadata')}</label>
          {/if}
          <button disabled={busy || (evidence.writer_visibility === 'public' && !publicConsent)} onclick={approve}>
            {$tStore('project.remoteReqConsent')}
          </button>
        {:else}
          <div role="status">{evidence?.detail ?? $tStore('project.remoteReqChecking')}</div>
          <button disabled={busy} onclick={() => prepare(reviewParent)}>{$tStore('project.remoteReqRetry')}</button>
        {/if}
      </div>
    {/if}
    {#if issued}
      <div class="controls">
        <input value={issued} readonly aria-label={$tStore('project.remoteReqLink')} />
        <button onclick={copy}>{$tStore('project.remoteReqCopy')}</button>
      </div>
    {/if}
    {#each routes as route (route.id)}
      <div class="controls">
        <strong>{route.server} ↔ {route.microservice}</strong>
        <span role="status">{route.status}</span>
        <button disabled={busy} onclick={() => retry()}>{$tStore('project.remoteReqRetry')}</button>
        {#if !route.revoked}
          <button disabled={busy} onclick={() => retry(route)}>{$tStore('project.remoteReqRevoke')}</button>
        {/if}
      </div>
      <div class="paths">
        <code>{route.outbox}</code>
        <code>{route.inbox}</code>
      </div>
    {/each}
    {#if error}<p role="alert">{error}</p>{/if}
  </section>
{/if}

<style>
  section { display: grid; gap: 8px; margin: 12px 0; padding: 12px; border: 1px solid var(--border); border-radius: 6px; background: var(--surface); }
  h3, p { margin: 0; font-size: 13px; }
  .controls { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; font-size: 12px; }
  .controls input { flex: 1; min-width: 160px; }
  button, select, input { font: inherit; color: var(--text); background: var(--surface); border: 1px solid var(--border); border-radius: 4px; padding: 5px 8px; }
  button { cursor: pointer; }
  button:disabled { opacity: .55; cursor: default; }
  .review { display: grid; justify-items: start; gap: 6px; font-size: 12px; }
  .paths { display: grid; gap: 4px; color: var(--text-muted); overflow-wrap: anywhere; font-size: 11px; }
  span, .review div { color: var(--text-muted); }
</style>
