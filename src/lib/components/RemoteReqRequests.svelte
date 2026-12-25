<script lang="ts">
  import { tStore } from '$lib/i18n';
  import { addToast } from '$lib/stores/ui';
  import { confirmRemoteReq, listRemoteReq, publishPublicRemoteReq,
    type RemoteReqRoute, type RemoteReqRequest } from '$lib/api/tauri-commands/remote-req';
  import { runProjectSync } from '$lib/sync-run';
  import { sharedErrorText } from '$lib/utils/sync-issues';

  let { projectId }: { projectId: number } = $props();
  let routes = $state<RemoteReqRoute[]>([]);
  let busy = $state(false);
  let sequence = 0;

  async function load(id: number) {
    const attempt = ++sequence;
    try {
      const data = await listRemoteReq(id);
      if (projectId === id && attempt === sequence) routes = data;
    } catch (e) {
      if (projectId === id && attempt === sequence) addToast(String(e), 'error');
    }
  }

  $effect(() => {
    const id = projectId;
    routes = [];
    void load(id);
    const timer = setInterval(() => void load(id), 5000);
    return () => clearInterval(timer);
  });

  async function act(route: RemoteReqRoute, req: RemoteReqRequest, publish: boolean) {
    const id = projectId;
    const revision = publish ? req.public_candidate : req.revision;
    if (!revision || busy) return;
    if (publish) {
      const warning = $tStore(req.public_path ? 'project.remoteReqPublicSource' : 'project.remoteReqPublicConfirm');
      const target = `${req.public_path ?? req.filename}\n${req.sender} → ${req.recipient}\nSHA-256: ${revision}`;
      const body = req.public_review?.body ? `\n${$tStore('project.remoteReqBodyHash')}: ${req.public_review.body}` : '';
      if (!window.confirm(`${warning}\n\n${target}${body}`)) return;
    }
    busy = true;
    try {
      if (publish) await publishPublicRemoteReq(id, route.id, req.filename, req.sender, revision, req.public_review);
      else await confirmRemoteReq(id, route.id, req.filename, revision);
      await runProjectSync(id);
      await load(id);
    } catch (e) {
      addToast(sharedErrorText(e), 'error');
    } finally {
      busy = false;
    }
  }
</script>

{#if routes.length}
  <section aria-label={$tStore('project.remoteReq')}>
    <h3>{$tStore('project.remoteReq')}</h3>
    {#each routes as route (route.id)}
      <div class="line">
        <strong>{route.server} ↔ {route.microservice}</strong>
        <span role="status">{route.participant ? $tStore('project.remoteReqParticipant') : route.status}</span>
        {#if route.participant}<code>{route.outbox || route.inbox}</code>{/if}
      </div>
      {#each route.requests as req (`${req.sender}:${req.filename}`)}
        <div class="line">
          <strong>{req.filename}</strong>
          <span>{req.sender} → {req.recipient}</span>
          {#if req.closing}
            <span>{$tStore('project.remoteReqClosing')}</span>
          {:else if req.revision}
            <button disabled={busy} onclick={() => act(route, req, false)}>{$tStore('project.remoteReqClose')}</button>
          {/if}
          {#if req.public_candidate}
            <button disabled={busy} onclick={() => act(route, req, true)}>{$tStore('project.remoteReqPublic')}</button>
          {/if}
        </div>
      {/each}
    {/each}
  </section>
{/if}

<style>
  section { display: grid; gap: 6px; margin: 12px 0; padding: 12px; border: 1px solid var(--border); border-radius: 6px; }
  h3 { font-size: 13px; margin: 0; }
  .line { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; font-size: 12px; }
  span { color: var(--text-muted); }
  button { color: var(--text); background: var(--surface); border: 1px solid var(--border); border-radius: 4px; padding: 4px 8px; cursor: pointer; }
</style>
