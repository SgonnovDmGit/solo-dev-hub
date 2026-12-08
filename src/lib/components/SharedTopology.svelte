<script lang="ts">
  import { listSharedTopology, topologyPublicationStatus, type SharedTopologyView, type TopologyPublicationStatus } from '$lib/api/tauri-commands';
  import { tStore, type TranslationKey } from '$lib/i18n';
  import { sharedStates } from '$lib/stores/shared';

  let { projectId = null, repoId = null }: { projectId?: number | null; repoId?: number | null } = $props();
  let rows = $state<SharedTopologyView[]>([]);
  let publication = $state<TopologyPublicationStatus | null>(null);

  $effect(() => {
    const scope = { projectId, repoId };
    void $sharedStates;
    let live = true;
    let busy = false;
    rows = [];
    publication = null;
    async function load() {
      if (busy) return;
      busy = true;
      try {
        const [next, status] = await Promise.all([
          listSharedTopology(scope.projectId, scope.repoId),
          topologyPublicationStatus(scope.repoId, scope.projectId),
        ]);
        if (live) { rows = next; publication = status; }
      } catch {
        // A transient IPC/DB failure must not present a cached source as current.
        if (live) rows = rows.map(row => ({
          ...row, unavailable_reason: row.unavailable_reason ?? 'refresh',
        }));
      } finally {
        busy = false;
      }
    }
    void load();
    // Startup maintenance can settle without invoking the UI sync action.
    const timer = setInterval(load, 5000);
    return () => { live = false; clearInterval(timer); };
  });
</script>

{#if rows.length || publication}
  <section aria-label={$tStore('project.sharedTopology')}>
    <h3>{$tStore('project.sharedTopology')}</h3>
    {#if publication}
      <p class="state" role="status">{$tStore(`project.topologyPublication.${publication}` as TranslationKey)}</p>
    {/if}
    {#each rows as row (`${row.identity.owner}/${row.identity.pointer.project_uuid}:${row.source_repo}`)}
      <div class="source">
        <div class="heading">
          <strong>{row.display_name}</strong>
          <span class="source-name">{row.source_repo}</span>
          {#if row.unavailable_reason}
            <span class="state" title={row.unavailable_reason === 'refresh' ? undefined : row.unavailable_reason}>
              {$tStore('project.sharedTopologyUnavailable')}
            </span>
          {/if}
        </div>
        <div class="provenance" title={row.anchor_revision}>
          {row.identity.pointer.anchor} · {row.identity.pointer.dev_ref}
        </div>
        {#if row.parts.length || row.microservices.length}
          <ul>
            {#each row.parts as part (part.github)}
              <li>{$tStore(`role.${part.role}` as TranslationKey)}: <span>{part.github}</span></li>
            {/each}
            {#each row.microservices as edge (edge.microservice_server)}
              <li>{edge.name} <span>{edge.microservice_server}</span></li>
            {/each}
          </ul>
        {/if}
      </div>
    {/each}
  </section>
{/if}

<style>
  section { margin-block: 12px; }
  h3 { font-size: 13px; margin-block: 0 8px; color: var(--text); }
  .source { padding-block: 8px; border-top: 1px solid var(--border); }
  .heading { display: flex; flex-wrap: wrap; align-items: baseline; gap: 4px 12px; }
  .source-name, .provenance, li > span { color: var(--text-muted); }
  .state, .provenance { font-size: 12px; }
  .state { color: var(--text-muted); }
  ul { padding-inline-start: 20px; margin-block: 6px 0; }
  li > span { margin-inline-start: 4px; }
</style>
