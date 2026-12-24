<script lang="ts">
  import {
    listTopologyEvidenceRequests, topologyPublicationStatus, type TopologyEvidenceRequest,
  } from '$lib/api/tauri-commands';
  import { tStore } from '$lib/i18n';
  import { sharedStates } from '$lib/stores/shared';
  import { approvePrivateTopology } from '$lib/stores/topology-evidence';
  import ConfirmDialog from './ConfirmDialog.svelte';

  let { projectId }: { projectId: number } = $props();
  let review = $state<TopologyEvidenceRequest | null>(null);
  let confirm = $state<TopologyEvidenceRequest | null>(null);
  let approving = $state(false);
  let approvalError = $state(false);
  let generation = 0;

  async function approve() {
    const request = confirm;
    const attempt = generation;
    confirm = null;
    if (!request || review?.request_id !== request.request_id || approving) return;
    review = null;
    approving = true;
    approvalError = false;
    try {
      await approvePrivateTopology(request);
    } catch {
      if (attempt === generation) approvalError = true;
    } finally {
      if (attempt === generation) approving = false;
    }
  }

  $effect(() => {
    const id = projectId;
    void $sharedStates;
    generation++;
    let live = true;
    let busy = false;
    review = null;
    confirm = null;
    approving = false;
    approvalError = false;
    async function load() {
      if (busy) return;
      busy = true;
      try {
        const status = await topologyPublicationStatus(null, id);
        const requests = live && status === 'approval_required'
          ? await listTopologyEvidenceRequests()
          : [];
        if (live) {
          review = requests.find(request => request.project_id === id && request.private_anchor_review) ?? null;
          if (confirm && review?.request_id !== confirm.request_id) confirm = null;
        }
      } catch {
        if (live) {
          review = null;
          confirm = null;
        }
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

{#if review || approvalError}
  <div class="publication-review">
    {#if review}
      <button class="review" disabled={approving} onclick={() => { confirm = review; }}>
        {$tStore('project.topologyReview')}
      </button>
    {/if}
    {#if approvalError}<p class="state" role="alert">{$tStore('project.topologyReviewError')}</p>{/if}
  </div>
{/if}

{#if confirm?.private_anchor_review}
  <ConfirmDialog title={$tStore('project.topologyReview')}
    message={$tStore('project.topologyReviewMessage')}
    onConfirm={approve} onCancel={() => { confirm = null; }}>
    <p>{$tStore('project.topologyReviewAudience')} <strong>{confirm.destination}</strong> · <code>{confirm.private_anchor_review.branch}</code></p>
    <p>{$tStore('project.topologyReviewRepos')}</p>
    <ul class="review-repos">
      {#each confirm.private_anchor_review.non_public_repos as repo (repo)}
        <li>{repo}</li>
      {/each}
    </ul>
  </ConfirmDialog>
{/if}

<style>
  .publication-review { margin-block: 12px; }
  .state { font-size: 12px; color: var(--text-muted); }
  ul { padding-inline-start: 20px; margin-block: 6px 0; }
  .review { color: var(--text); background: var(--surface); border: 1px solid var(--border); border-radius: 4px; padding: 5px 8px; cursor: pointer; }
  .review-repos { max-height: 35vh; overflow: auto; margin-block-end: 12px; }
</style>
