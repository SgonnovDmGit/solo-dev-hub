import { invoke } from '@tauri-apps/api/core';
import type { IgnoreFix } from '$lib/types';
import { refreshProposalsSummary } from '$lib/stores/proposals';
import type { PublishedHeads, SyncResult, RequirementInfo, RepoRename, CodexEdgeInfo, PeerChannelInfo, InitDocsOutcome, SyncGlobalClaudeResult, SharedPreflight, SharedMergeResult, SharedDisableResult, ApproveJoinResult, ExchangeHold, MemberOptions, JoinRequest, ProjectStructure, ParticipantActivity, ChronologyStatus } from '$lib/types';


// ── Requirements sync commands ──────────────────────────────────────────────

export async function syncGlobalClaudeMd(): Promise<SyncGlobalClaudeResult> {
  return await invoke<SyncGlobalClaudeResult>('sync_global_claude_md');
}

export async function initDocsForRepo(repoId: number): Promise<InitDocsOutcome> {
  return invoke<InitDocsOutcome>('init_docs_for_repo', { repoId });
}

export async function syncProject(projectId: number, focusRepo?: number, automatic = false): Promise<SyncResult> {
  const result = await invoke<SyncResult>('sync_project', { projectId, focusRepo, automatic });
  void refreshProposalsSummary();
  return result;
}

/** Closes a run of automatic syncs: commits their files, once for the portfolio. */
export async function finishAutomaticSync(): Promise<SyncResult> {
  const result = await invoke<SyncResult>('finish_automatic_sync');
  void refreshProposalsSummary();
  return result;
}

/** T-000334: resolves once every one of these repos has been free at least once. */
export async function waitForRepos(ids: number[]): Promise<void> {
  return invoke<void>('wait_for_repos', { ids });
}

/** F-000044: probe the repos that are in no shared project yet for the owner's
 *  shared structure and sync every project they land in (the contributor's
 *  join: project created, role assigned, join request sent). */
export async function probeSharedRepos(repoId?: number): Promise<SyncResult> {
  const result = await invoke<SyncResult>('probe_shared_repos', { repoId });
  void refreshProposalsSummary();
  return result;
}

/** T-000198: the branch the repo's checkout is on now (live, not stored);
 *  null when there is no local git checkout or HEAD is detached / unborn. */
export async function getRepoCurrentBranch(repoId: number): Promise<string | null> {
  return invoke<string | null>('get_repo_current_branch', { repoId });
}

export async function listProjectRequirements(projectId: number): Promise<RequirementInfo[]> {
  return invoke<RequirementInfo[]>('list_project_requirements', { projectId });
}

// T-000173: codex broadcast edges (svod → consumer repo, per lane) for the sync screen.
export async function listCodexEdges(projectId: number): Promise<CodexEdgeInfo[]> {
  return invoke<CodexEdgeInfo[]>('list_codex_edges', { projectId });
}

export async function confirmRequirement(
  projectId: number,
  filename: string,
  sourceRepoId: number,
  targetRepoId: number,
  expectedRevision: string,
): Promise<'confirmed' | 'queued' | 'waiting_for_source'> {
  return invoke('confirm_requirement', { projectId, filename, sourceRepoId, targetRepoId, expectedRevision });
}

// ── Rename log (F-033) ────────────────────────────────────────────────────────

export async function listRenamesForRepo(repoId: number): Promise<RepoRename[]> {
  return invoke<RepoRename[]>('list_renames_for_repo', { repoId });
}

// ── T-000137: per-repo auto-commit branch selector ─────────────────────────────

export async function getAutocommitBranch(repoId: number): Promise<string | null> {
  return invoke<string | null>('get_autocommit_branch', { repoId });
}

export async function setAutocommitBranch(repoId: number, branch: string | null): Promise<void> {
  return invoke<void>('set_autocommit_branch', { repoId, branch });
}

// T-000193: peer channels (InOutBox) touching a project.
export async function listPeerChannels(projectId: number): Promise<PeerChannelInfo[]> {
  return invoke<PeerChannelInfo[]>('list_peer_channels', { projectId });
}

// ── F-000044 / T-000220: shared (contributor-mode) repos ─────────────────────

export async function sharedModePreflight(repoId: number): Promise<SharedPreflight> {
  return invoke<SharedPreflight>('shared_mode_preflight', { repoId });
}

/** T-000227: store the outcome of a GitHub administrator check. Resolves to true
 *  when `login` became an administrator of the repo with this call (it was not
 *  one before). Only a successful API answer may be reported. */
export async function setSharedAdminVerified(repoFullName: string, login: string, admin: boolean): Promise<boolean> {
  return invoke<boolean>('set_shared_admin_verified', { repoFullName, login, admin });
}

/** A changed preflight must be shown again, even when the first was empty. */
export async function enableSharedMode(repoId: number, snapshotId: string): Promise<SharedPreflight | null> {
  return invoke<SharedPreflight | null>('enable_shared_mode', { repoId, snapshotId });
}

export async function fixInoutboxIgnore(repoId: number, snapshotId: string): Promise<IgnoreFix> {
  return invoke<IgnoreFix>('fix_inoutbox_ignore', { repoId, snapshotId });
}

/** T-000243: the owner's per-repo `docs/superpowers/` switch (the checkbox
 *  next to the shared-mode switch). A local preference published by the next
 *  sync in `.sdh/project.json`; settable before shared mode is enabled.
 *  Resolves to a warning note when the flag was switched ON for a repo that
 *  already shares while user `.gitignore` rules still hide the folder (the
 *  next sync reports it as an issue too). */
export async function setRepoShareSpecs(repoId: number, shareSpecs: boolean): Promise<string | null> {
  return invoke<string | null>('set_repo_share_specs', { repoId, shareSpecs });
}

/** T-000264: the owner's per-repo choice of who decides rule proposals. */
export async function setRepoRuleProposalsMode(repoId: number, mode: 'auto' | 'manual'): Promise<void> {
  return invoke<void>('set_repo_rule_proposals_mode', { repoId, mode });
}

export async function disableSharedMode(repoId: number): Promise<SharedDisableResult> {
  return invoke<SharedDisableResult>('disable_shared_mode', { repoId });
}

/**
 * Owner: record a decision about the exact request shown in the list.
 * Maintenance checks the published request again before publishing approval.
 */
export async function approveJoinRequest(repoId: number, login: string, branch: string): Promise<ApproveJoinResult> {
  return invoke<ApproveJoinResult>('approve_join_request', { repoId, login, branch });
}

/** T-000362: why letters of this repo are not moving, from the last syncs. */
export async function sharedExchangeHolds(repoId: number): Promise<ExchangeHold[]> {
  return invoke<ExchangeHold[]>('shared_exchange_holds', { repoId });
}

/** T-000358, owner: the branches `login` can be moved to and what removal means. Asks GitHub. */
export async function sharedMemberOptions(repoId: number, login: string): Promise<MemberOptions> {
  return invoke<MemberOptions>('shared_member_options', { repoId, login });
}

/** T-000358, owner: give `login` another branch; `null` removes them. */
export async function changeSharedMember(repoId: number, login: string, branch: string | null): Promise<ProjectStructure> {
  return invoke<ProjectStructure>('change_shared_member', { repoId, login, branch });
}

/** T-000358: a removed participant asks the owner to take them back. */
export async function askToReturn(repoId: number): Promise<void> {
  return invoke<void>('ask_to_return', { repoId });
}

export async function sharedChronologyStatus(repoId: number): Promise<ChronologyStatus> {
  return invoke<ChronologyStatus>('shared_chronology_status', { repoId });
}

/** Contributor: trust the owner's changed dev branch again. */
export async function acceptNewMainBranch(repoId: number): Promise<void> {
  return invoke<void>('accept_new_main_branch', { repoId });
}

/** The "merge" button of a diverged shared branch. */
export async function mergeSharedUpstream(repoId: number): Promise<SharedMergeResult> {
  return invoke<SharedMergeResult>('merge_shared_upstream', { repoId });
}

export async function listJoinRequests(repoId: number): Promise<JoinRequest[]> {
  return invoke<JoinRequest[]>('list_join_requests', { repoId });
}

export function queuedJoinApprovals(repoId: number): Promise<string[]> {
  return invoke<string[]>('queued_join_approvals', { repoId });
}

export async function getRepoStructure(repoId: number): Promise<ProjectStructure | null> {
  return invoke<ProjectStructure | null>('get_repo_structure', { repoId });
}

/** Owner: when each participant's install last pushed a sync commit. */
export async function sharedParticipantsActivity(repoId: number): Promise<ParticipantActivity[]> {
  return invoke<ParticipantActivity[]>('shared_participants_activity', { repoId });
}

/** Shared repos (`owner/name`) whose branch tips are worth asking GitHub about. */
export async function listSharedHeadTargets(): Promise<string[]> {
  return invoke<string[]>('list_shared_head_targets');
}

/** T-000347: branch tips by repo; the backend skips repos where nothing moved.
 *  Returns whether a repo became public or private. */
export async function submitSharedHeads(answers: PublishedHeads[]): Promise<boolean> {
  return invoke<boolean>('submit_shared_heads', { answers });
}

/** T-000345: the owner agrees to publish SDH documents in a public repo. */
export async function allowPublicSharing(repoId: number): Promise<void> {
  return invoke<void>('allow_public_sharing', { repoId });
}
