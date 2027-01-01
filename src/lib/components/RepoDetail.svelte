<script lang="ts">
  import { formatSyncIssues, sharedErrorText, toastSyncIssues } from '$lib/utils/sync-issues';
  import { open } from '@tauri-apps/plugin-dialog';
  import { listen } from '@tauri-apps/api/event';
  import { onMount } from 'svelte';
  import { allRepos, assignRepo, loadAllRepos, isSyncing, adminRepos } from '$lib/stores/repos';
  import { projects, loadProjects } from '$lib/stores/projects';
  import { currentScreen, selectedRepoId, deployDrillTarget } from '$lib/stores/ui';
  import { loadBugsForRepo as storeLoadBugsForRepo, clearBugs } from '$lib/stores/bugs';
  import { setRepoLocalPath, cloneRepoTo, getRepoStatsSummary, deleteRepository, setDeployTarget, listTemplateLanguages, initDocsForRepo, updateRepoDescription, listRenamesForRepo, checkGitAvailableForRepo, getAutocommitBranch, setAutocommitBranch, getRepoCurrentBranch, getRepoStructure, listJoinRequests, queuedJoinApprovals, approveJoinRequest, sharedExchangeHolds, sharedParticipantsActivity, setProjectAutoSync, sharedChronologyStatus } from '$lib/api/tauri-commands';
  import type { RepoRename, ProjectStructure, JoinRequest, ParticipantActivity, SyncIssue, ChronologyStatus, ExchangeHold } from '$lib/types';
  import { deleteRepoOnGitHub, splitRepoFullName, listBranches, type BranchInfo } from '$lib/api/github';
  import { centerErrorMessage } from '$lib/utils/center-errors';
  import { addToast } from '$lib/stores/ui';
  import { getRoleLabel, getDisplayName, type Role } from '$lib/types';
  import type { StatsSummary as StatsSummaryData } from '$lib/types';
  import { tStore, locale } from '$lib/i18n';
  import { pat, autoSyncEnabled, saveAutoSyncEnabled } from '$lib/stores/settings';
  import BugNotes from './BugNotes.svelte';
  import EmptyState from './EmptyState.svelte';
  import StatsSummary from './StatsSummary.svelte';
  import RecentActivityFeed from './RecentActivityFeed.svelte';
  import ConfirmDialog from './ConfirmDialog.svelte';
  import SecretsPanel from './SecretsPanel.svelte';
  import TasksTab from './TasksTab.svelte';
  import DoneTab from './DoneTab.svelte';
  import { syncTasksForRepo } from '$lib/api/tauri-commands';
  import RepoChangelogTab from './RepoChangelogTab.svelte';
  import DeployScreen from './DeployScreen.svelte';
  import UntrackGitignoredDialog from './UntrackGitignoredDialog.svelte';
  import { toastRulesFindings } from '$lib/utils/rules-report';
  import { runProjectSync, runSharedProbe } from '$lib/sync-run';
  import { chooseSyncAction } from '$lib/utils/sync-target';
  import { sharedStates, githubLogin, refreshShared } from '$lib/stores/shared';
  import SharedModeChip from './SharedModeChip.svelte';
  import SharedStatusLine from './SharedStatusLine.svelte';
  import ParticipantsTab from './ParticipantsTab.svelte';
  import {
    canToggleSharedMode, isContributorRole, isSharedRepo, buildParticipantRows, pendingRequestCount,
    myBandLabel, requestsWaitingKey, autoSyncOffHint, activityByLogin,
  } from '$lib/utils/shared-mode';

  const roleKeys: Role[] = ['server', 'admin_client', 'client', 'test_client', 'landing', 'tool', 'other'];
  const roles = roleKeys.map((key) => [key, getRoleLabel(key)] as [Role, string]);

  const repo = $derived($allRepos.find((r) => r.id === $selectedRepoId) ?? null);

  // T-050 v0.21.0: inline-edit display name for local-only repos + rename history list
  const isLocalOnly = $derived(repo ? repo.github_name === null : false);
  let editingName = $state(false);
  let editNameValue = $state('');
  let renames = $state<RepoRename[]>([]);
  // T-000137: per-repo auto-commit target branch for synced cross-repo files (empty = disabled).
  let autocommitBranch = $state('');
  // B-000028: branch suggestions for the auto-commit field (datalist). Fetched
  // from GitHub — needs a PAT and a full `owner/repo` name; the field stays a
  // free-text input, so an empty list just means no autocomplete (offline / no PAT).
  let branches = $state<BranchInfo[]>([]);
  // T-000198: the branch the checkout is on now — read live on open, never
  // stored. A mismatch with the configured branch pauses auto-commit; that is
  // repo state, shown here, not a sync error repeated on every sync.
  let currentBranch = $state<string | null>(null);
  const autocommitPaused = $derived(
    autocommitBranch !== '' && currentBranch !== null && currentBranch !== autocommitBranch,
  );
  // The paused-line template split around its {0} / {1} placeholders, so the
  // branch names can be rendered as code.
  const autocommitTitle = $derived(
    autocommitPaused
      ? $tStore('repoDetail.autocommitPaused').replace('{0}', currentBranch ?? '').replace('{1}', autocommitBranch)
      : $tStore('repoDetail.autocommitHint'),
  );

  // ── F-000044 / T-000223: contributor mode (shared repos) ───────────────────
  const sharedState = $derived(repo ? ($sharedStates.get(repo.id) ?? null) : null);
  const isShared = $derived(isSharedRepo(sharedState));
  // A contributor (or a helper whose request is pending) of someone else's repo.
  const isContributor = $derived(isContributorRole(sharedState));
  // This install is the owner's: the repo is shared and it is not a contributor.
  const isOwnerInstall = $derived(isShared && !isContributor);
  const showSharedToggle = $derived(
    repo ? canToggleSharedMode(repo.github_name, $githubLogin, sharedState, $adminRepos) : false,
  );
  let structure = $state<ProjectStructure | null>(null);
  let joinRequests = $state<JoinRequest[]>([]);
  let queuedApprovals = $state<string[]>([]);
  let chronology = $state<ChronologyStatus | null>(null);
  // The repo `structure` and `joinRequests` were loaded for; null while loading.
  let sharedDataRepoId = $state<number | null>(null);
  let sharedRead = 0;
  let structureLoaded = $state(false);
  let structureError = $state('');
  let requestsError = $state('');
  let approving = $state<string | null>(null);
  // Why switching shared mode on was refused (project / dev branch missing).
  let preflightErrors = $state<string[]>([]);

  const participantRows = $derived(
    buildParticipantRows(structure, isOwnerInstall ? joinRequests : [], $githubLogin, isOwnerInstall, queuedApprovals),
  );
  const requestCount = $derived(pendingRequestCount(participantRows));
  const myBand = $derived(
    sharedState?.shared_role === 'contributor' ? myBandLabel(structure, $githubLogin) : null,
  );

  // T-000237: the owner's view of when each participant last pushed.
  let participantActivity = $state<ParticipantActivity[]>([]);
  const activityMap = $derived(activityByLogin(participantActivity));

  async function loadParticipantActivity() {
    const id = repo?.id;
    if (id === undefined || !isOwnerInstall || activeTab !== 'participants') {
      participantActivity = [];
      return;
    }
    try {
      const list = await sharedParticipantsActivity(id);
      if (repo?.id === id) participantActivity = list;
    } catch {
      // Silent: the column stays "—".
      if (repo?.id === id) participantActivity = [];
    }
  }

  // T-000237: a contributor whose install will not sync this repo by itself.
  const autoSyncHint = $derived(
    repo ? autoSyncOffHint(sharedState, $autoSyncEnabled, repo.project_id, $projects) : null,
  );
  let enablingAutoSync = $state(false);

  async function handleEnableAutoSync() {
    const projectId = autoSyncHint?.projectId;
    if (projectId === null || projectId === undefined || enablingAutoSync) return;
    enablingAutoSync = true;
    try {
      await saveAutoSyncEnabled(true);
      await setProjectAutoSync(projectId, true);
      await loadProjects();
    } catch (err) {
      addToast(String(err), 'error');
    } finally {
      enablingAutoSync = false;
    }
  }

  // T-000362: why letters of this repo wait.
  let holds = $state<ExchangeHold[]>([]);

  async function loadSharedDetails() {
    const id = repo?.id;
    const read = ++sharedRead;
    const current = () => read === sharedRead && repo?.id === id;
    if (id === undefined || !isShared) {
      structure = null;
      joinRequests = [];
      queuedApprovals = [];
      sharedDataRepoId = null;
      structureLoaded = false;
      structureError = requestsError = '';
      holds = [];
      return;
    }
    const owner = isOwnerInstall;
    await Promise.all([
      sharedExchangeHolds(id).then(list => { if (current()) holds = list; }, e => console.warn('Exchange state:', e)),
      getRepoStructure(id).then(s => {
        if (current()) { structure = s; structureLoaded = true; structureError = ''; }
      }, e => { if (current()) { structure = null; structureError = String(e); } }),
      (owner ? Promise.all([listJoinRequests(id), queuedJoinApprovals(id)]) : Promise.resolve([[], []] as const)).then(([requests, queued]) => {
        if (current()) { joinRequests = [...requests]; queuedApprovals = [...queued]; sharedDataRepoId = id; requestsError = ''; }
      }, e => { if (current()) { joinRequests = []; queuedApprovals = []; sharedDataRepoId = null; requestsError = String(e); } }),
    ]);
  }

  // Another repo: drop the previous one's structure and requests at once, so
  // they are never shown (or approved) under the new repo while it loads.
  // Declared before the loader: effects run in declaration order.
  $effect(() => {
    void $selectedRepoId;
    structure = null;
    joinRequests = [];
    queuedApprovals = [];
    sharedDataRepoId = null;
    structureLoaded = false;
    structureError = requestsError = '';
    holds = [];
    preflightErrors = [];
  });

  // T-000239: re-read the structure and the join requests on every shared-state
  // refresh — after each sync the store holds new objects, and a request or a
  // structure update arrives without touching this repo's own role/status/mode
  // (the old signature string missed exactly that case).
  $effect(() => {
    void $selectedRepoId;
    void sharedState;
    void loadSharedDetails();
  });

  onMount(() => {
    const listeners = [
      listen<number>('shared-owner-fetched', ({ payload }) => {
        if (payload === repo?.id && isOwnerInstall) void loadSharedDetails();
      }),
      listen<[number, ProjectSyncStage]>('repo-sync-stage', ({ payload: [id, stage] }) => {
        if (id === syncingRepo) syncStage = stage;
      }),
    ].map(listener => listener.catch(() => undefined));
    return () => {
      for (const stop of listeners) void stop.then(unlisten => unlisten?.());
    };
  });

  // Reload the last-push column when the tab is shown, the repo changes, or the
  // shared state is refreshed (after every sync the store holds new objects).
  $effect(() => {
    void $selectedRepoId;
    void sharedState;
    void activeTab;
    void isOwnerInstall;
    void loadParticipantActivity();
  });

  // The shared state changed under an action of this screen: reload everything.
  async function handleSharedChanged() {
    await refreshShared();
    await loadSharedDetails();
  }

  async function handleApprove(login: string) {
    // Only for the repo the requests on screen were loaded for.
    if (!repo || approving || sharedDataRepoId !== repo.id) return;
    const request = joinRequests.find((r) => r.login === login);
    if (!request) return;
    const repoId = sharedDataRepoId;
    approving = login;
    try {
      const res = await approveJoinRequest(repoId, login, request.branch);
      // Distinguish recorded approval from observed publication.
      const key = res.published ? 'shared.approved' : 'shared.approvedPending';
      addToast(
        $tStore(key as any)
          .replace('{0}', login),
        res.published ? 'success' : 'info',
      );
      await handleSharedChanged();
    } catch (err) {
      addToast($tStore('shared.approveFailed' as any).replace('{0}', sharedErrorText(err)), 'error');
    } finally {
      approving = null;
    }
  }

  // Read the backend's latest outcome without running maintenance from the UI.
  $effect(() => {
    const id = repo?.id;
    chronology = null;
    if (id === undefined || !isShared || activeTab !== 'participants') return;
    let latest = 0;
    const read = () => {
      const request = ++latest;
      void sharedChronologyStatus(id).then(status => {
        if (request === latest) chronology = status;
      }, error => {
        if (request === latest) chronology = { state: 'blocked', phase: 'fetch', detail: String(error) };
      });
    };
    read();
    const timer = setInterval(read, 3000);
    return () => { ++latest; clearInterval(timer); };
  });

  async function loadRenames() {
    if (!repo) { renames = []; return; }
    try {
      const list = await listRenamesForRepo(repo.id);
      // db.rs::list_renames_for_repo returns ASC by id (chronological — required for sync replay).
      // For UI display we want freshest first → reverse on frontend.
      renames = [...list].reverse();
    } catch (e) {
      console.warn('rename history load failed', e);
      renames = [];
    }
  }

  async function loadAutocommitBranch() {
    if (!repo) { autocommitBranch = ''; return; }
    try {
      autocommitBranch = (await getAutocommitBranch(repo.id)) ?? '';
    } catch {
      autocommitBranch = '';
    }
  }

  // B-000028: fetch the repo's GitHub branches to populate the auto-commit
  // datalist. Mirrors DeployDetail's DEPLOY_BRANCH fetch — silent on failure so
  // the free-text field keeps working without a PAT / when offline.
  async function loadBranches() {
    branches = [];
    if (!repo || !$pat || !repo.github_name || !repo.github_name.includes('/')) return;
    const { owner, repo: name } = splitRepoFullName(repo.github_name);
    try {
      branches = await listBranches($pat, owner, name);
    } catch {
      branches = [];
    }
  }

  // T-000198: read the checkout's branch live (git, off the UI thread).
  async function loadCurrentBranch() {
    const id = repo?.id;
    if (id === undefined || !repo?.local_path) return;
    try {
      const branch = await getRepoCurrentBranch(id);
      // The repo may have changed while git ran.
      if (repo?.id === id) currentBranch = branch;
    } catch {
      currentBranch = null;
    }
  }

  // B-000028 loaded the saved auto-commit branch and then, when it was empty,
  // silently persisted `dev` if the repo had such a branch. That turned *opening
  // a repo card* into opting it into auto-commit for a setting nobody chose.
  // Auto-commit writes commits — it is opt-in, always. The branch list is still
  // loaded for the picker; nothing is written.
  async function loadAutocommitState() {
    // Cleared before anything awaits: otherwise the new repo's configured branch
    // briefly sits next to the previous repo's checkout branch and flashes a
    // false "paused" line.
    currentBranch = null;
    await loadAutocommitBranch();
    await Promise.all([loadCurrentBranch(), loadBranches()]);
  }

  $effect(() => {
    void $selectedRepoId;
    loadRenames();
    void loadAutocommitState();
  });

  function startEditName() {
    if (!isLocalOnly || !repo) return;
    editNameValue = repo.description ?? '';
    editingName = true;
  }
  function cancelEditName() { editingName = false; editNameValue = ''; }
  async function saveEditName() {
    if (!repo) return;
    const newDesc = editNameValue.trim();
    if (!newDesc || newDesc === (repo.description ?? '')) { editingName = false; return; }
    try {
      await updateRepoDescription(repo.id, newDesc);
      await loadAllRepos();
      await loadRenames();
    } finally {
      editingName = false;
    }
  }
  function fmtRenameDate(iso: string): string { return iso.slice(0, 10); }
  function autoFocus(node: HTMLInputElement) { node.focus(); node.select(); }

  function formatDate(iso: string | null): string {
    if (!iso) return '—';
    return new Date(iso).toLocaleDateString($locale === 'ru' ? 'ru-RU' : 'en-US', {
      year: 'numeric', month: 'short', day: 'numeric',
    });
  }

  async function handleProjectChange(e: Event) {
    if (!repo) return;
    const select = e.target as HTMLSelectElement;
    const projectId = select.value === '' ? null : Number(select.value);
    const targetType = $projects.find((p) => p.id === projectId)?.project_type;
    const updated = await assignRepo(repo.id, projectId, targetType === 'center' ? 'center' : repo.role);
    if (!updated) select.value = repo.project_id?.toString() ?? '';
    await loadAllRepos();
  }

  async function handleRoleChange(e: Event) {
    if (!repo) return;
    const val = (e.target as HTMLSelectElement).value;
    const role = val === '' ? null : val;
    const result = await assignRepo(repo.id, repo.project_id, role);
    if (!result) {
      (e.target as HTMLSelectElement).value = repo.role ?? 'other';
    }
    await loadAllRepos();
  }

  // Clicking Sync can itself fire the branch field's change event. Serialize
  // saves for that repo and let the click wait for its own selection.
  const branchWrites = new Map<number, Promise<boolean>>();

  async function handleAutocommitBranchChange(e: Event) {
    if (!repo) return;
    const id = repo.id;
    const val = (e.target as HTMLInputElement).value.trim();
    autocommitBranch = val;
    const write = (branchWrites.get(id) ?? Promise.resolve(true))
      .then(() => setAutocommitBranch(id, val || null))
      .then(() => true, err => {
        addToast(String(err), 'error');
        return false;
      });
    branchWrites.set(id, write);
    const saved = await write;
    if (branchWrites.get(id) !== write) return;
    branchWrites.delete(id);
    if (!saved && repo?.id === id) await loadAutocommitBranch();
    if (saved && repo?.id === id && isContributor) await refreshShared();
  }

  async function handleSetLocalPath() {
    if (!repo) return;
    // The dialog is async: the choice belongs to the card it was opened from.
    const { id, local_path } = repo;
    try {
      const selected = await open({
        directory: true,
        title: $tStore('repo.selectFolder' as any),
        defaultPath: local_path ?? undefined,
      });
      if (!selected) return;
      await setRepoLocalPath(id, selected as string);
      await loadAllRepos();
    } catch (err) {
      addToast(String(err), 'error');
    }
  }

  async function loadBugsForRepo() {
    if (!repo) {
      clearBugs();
      return;
    }
    const hasLocalPath = Boolean(repo.local_path);
    await storeLoadBugsForRepo(repo.id, hasLocalPath);
  }

  // Reload bugs when selected repo changes. v0.16.0: DB-centric, no flush needed
  // (create/resolve/reject/update commands persist immediately via SQLite).
  $effect(() => {
    if ($selectedRepoId) {
      loadBugsForRepo();
    }
  });

  // v0.20.0: sync tasks once per repo on mount. TasksTab/DoneTab lazy-read DB
  // afterwards. Idempotent — first call marks tasks_migrated_at; subsequent
  // calls diff against DB and emit events for changes.
  $effect(() => {
    if ($selectedRepoId != null) {
      syncTasksForRepo($selectedRepoId).catch((e) => console.warn('sync_tasks failed', e));
    }
  });

  // Stats state (v0.16.0: live-computed from bugs table via VIEW; no manual reset)
  let repoSummary = $state<StatsSummaryData | null>(null);

  // B-003: delete repo state
  let showDeleteConfirm = $state(false);
  let deleteOptGitHub = $state(false);
  let deleteOptClearGit = $state(false);
  let deleteTypedName = $state('');

  // B-003: deploy target state
  let deployTargetOptions = $state<string[]>([]);

  // F-000041: gate untrack button on git CLI + .git/ availability.
  // Default false → button not rendered until backend confirms both.
  let canUntrack = $state(false);
  let showUntrackDialog = $state(false);

  // B-000015 follow-up: do NOT reset canUntrack synchronously on repo change —
  // that caused the untrack button to flash out + back in on every sidebar
  // click (and the init-docs button next to it visually jittered from the
  // flex-row reflow). Keep the previous value until the async check resolves.
  // Stale-response guard (`repo?.id === repoId`) protects against the case
  // where user clicks repo A → repo B and A's response arrives after B's.
  $effect(() => {
    if (!repo) {
      canUntrack = false;
      return;
    }
    const repoId = repo.id;
    checkGitAvailableForRepo(repoId)
      .then((v) => {
        if (repo?.id === repoId) canUntrack = v;
      })
      .catch(() => {
        if (repo?.id === repoId) canUntrack = false;
      });
  });

  // F-021: tabs in RepoDetail. T-000080: Deploy moved from separate screen to tab.
  type Tab = 'bugs' | 'tasks' | 'done' | 'changelog' | 'participants' | 'deploy' | 'secrets' | 'stats';
  let activeTab = $state<Tab>('bugs');

  // F-000044: a hidden tab cannot stay active (repo switch, mode switched off,
  // or a contributor's repo: Deploy and Secrets are the owner's business).
  $effect(() => {
    if (activeTab === 'participants' && !isShared) activeTab = 'bugs';
    if (isContributor && (activeTab === 'deploy' || activeTab === 'secrets')) activeTab = 'bugs';
  });

  // v1.2.0 deploy-report drill-down: when DeployReport arms deployDrillTarget
  // for this repo, jump to the Deploy tab. DeployScreen (keyed by repo.id) then
  // consumes the target to open that env's detail and clears it. We only switch
  // the tab here — clearing is DeployScreen's job so it sees the target on mount.
  $effect(() => {
    const target = $deployDrillTarget;
    if (target && repo && target.repoId === repo.id) {
      activeTab = 'deploy';
    }
  });

  $effect(() => {
    listTemplateLanguages()
      .then((langs) => {
        // `_global` — это шаблоны общих файлов (.gitignore, todo.md skeleton и т.п.),
        // не deploy target. Отфильтровываем из выпадашки.
        deployTargetOptions = langs
          .map(l => l.language_key)
          .filter(k => k !== '_global');
      })
      .catch(() => { deployTargetOptions = []; });
  });

  async function handleDeployTargetChange(e: Event) {
    if (!repo) return;
    const val = (e.target as HTMLSelectElement).value;
    await setDeployTarget(repo.id, val === '' ? null : val);
    await loadAllRepos();
  }

  // T-000235: the repo's own Sync button. A repo in a project syncs that project;
  // a repo without one (a contributor's, not linked yet) is probed for the
  // owner's structure, which links it to a project.
  type ProjectSyncStage = 'waiting_for_repo' | 'shared_refs' | 'related_repos' | 'docs' | 'exchange' | 'publish' | 'other_repos';
  let syncingRepo = $state<number | null>(null);
  let syncStage = $state<ProjectSyncStage>('shared_refs');

  async function syncProjectFromCard(projectId: number, repoId: number) {
    syncStage = 'shared_refs';
    syncingRepo = repoId;
    try {
      await runProjectSync(projectId, repoId);
    } finally {
      syncingRepo = null;
    }
  }

  // F-000045: the clone offer for a GitHub repo without a local folder. One
  // object holds the whole run — confirm dialog, folder picker, `clone_repo_to`,
  // the bind and the follow-up sync — captured before the first await, so a
  // repo switch mid-flight can never bind or sync another repo. `dialog` drops
  // as soon as the user answers while the rest keeps the button busy.
  let cloneFlow = $state<{ id: number; name: string; projectId: number | null; dialog: boolean } | null>(null);
  const cloneBusy = $derived(cloneFlow !== null);
  const syncBusy = $derived(syncingRepo !== null || $isSyncing || cloneBusy);
  // While a clone runs, the button names what it is doing instead of «Синк».
  const syncButtonLabel = $derived(
    cloneFlow
      ? $tStore('repo.cloneBusy' as any).replace('{0}', cloneFlow.name)
      : $tStore('repo.syncButton' as any),
  );

  // F-000045: a rejected `clone_repo_to` arrives as a SyncIssue-shaped object,
  // so String(err) would render "[object Object]". Anything else is an IPC
  // error outside the contract.
  function isSyncIssueLike(err: unknown): err is SyncIssue {
    return (
      typeof err === 'object' &&
      err !== null &&
      typeof (err as SyncIssue).code === 'string' &&
      typeof (err as SyncIssue).subject === 'string'
    );
  }

  async function handleSyncRepo() {
    if (!repo || syncBusy) return;
    const id = repo.id;
    const write = branchWrites.get(id);
    if (write && (!(await write) || repo?.id !== id || syncBusy || branchWrites.has(id))) return;
    // F-000045: a repo without a local folder offers to clone itself first;
    // a local-only repo has nothing to clone from and keeps the existing
    // «Указать папку» affordance (handleSetLocalPath is unchanged).
    if (!repo.local_path) {
      if (!repo.github_name) {
        addToast($tStore('repo.cloneNoGithub' as any), 'error');
        return;
      }
      cloneFlow = { id: repo.id, name: getDisplayName(repo), projectId: repo.project_id, dialog: true };
      return;
    }
    const action = chooseSyncAction(repo.project_id, sharedState?.shared_role === 'pending');
    if (action.kind === 'project') {
      await syncProjectFromCard(action.projectId, repo.id);
    } else {
      await runSharedProbe(repo.id);
    }
  }

  // F-000045: confirmed the clone — pick the folder, clone, bind, then run the
  // ordinary sync for the repo the click started from (chooseSyncAction decides
  // project vs shared mode; cloning never enables shared mode or changes roles).
  async function handleCloneConfirm() {
    const target = cloneFlow;
    if (!target) return;
    cloneFlow = { ...target, dialog: false };
    try {
      const picked = await open({ directory: true, title: $tStore('repo.selectFolder' as any) });
      // Cancelling the confirm or the picker is a silent no-op: no clone, no
      // bind, no sync, no error toast.
      if (!picked) return;
      const bound = await cloneRepoTo(target.id, picked as string);
      await loadAllRepos();
      await loadCurrentBranch();
      // Says the folder is bound and the sync started — never that the sync
      // succeeded; runProjectSync / runSharedProbe report their own outcome.
      addToast(
        $tStore('repo.cloneSuccess' as any)
          .replace('{0}', target.name)
          .replace('{1}', bound.local_path ?? (picked as string)),
        'success',
      );
      const action = chooseSyncAction(target.projectId);
      if (action.kind === 'project') {
        await syncProjectFromCard(action.projectId, target.id);
      } else {
        await runSharedProbe(target.id);
      }
    } catch (err) {
      if (isSyncIssueLike(err)) {
        addToast(formatSyncIssues([err]), 'error');
      } else {
        addToast(String(err), 'error');
      }
    } finally {
      cloneFlow = null;
    }
  }

  // F-000045: declining the dialog ends the flow quietly.
  function handleCloneCancel() {
    cloneFlow = null;
  }

  async function handleInitDocs() {
    if (!repo) return;
    try {
      const outcome = await initDocsForRepo(repo.id);
      const created = outcome.updated;
      if (created.length === 0) {
        addToast($tStore('toast.docsAlreadyExist' as any), 'info');
      } else {
        addToast(
          $tStore('toast.docsInitialized' as any).replace('{0}', created.join(', ')),
          'success'
        );
      }
      // T-000207: init docs re-renders this repo's rule copies, collecting
      // pending hand-backs across the portfolio first.
      toastRulesFindings(outcome.rules);
      if (outcome.rules.errors.length > 0) {
        toastSyncIssues($tStore('toast.ruleApplyErrors' as any), outcome.rules.errors, 'error');
      }
    } catch (err) {
      addToast(String(err), 'error');
    }
  }

  let deleting = $state(false);

  function openDeleteDialog() {
    deleteOptGitHub = false;
    deleteOptClearGit = false;
    deleteTypedName = '';
    showDeleteConfirm = true;
  }

  async function handleDeleteRepo() {
    if (!repo) return;
    const name = getDisplayName(repo);
    if (deleteTypedName !== name) return;

    deleting = true;
    try {
      // The DB must accept the deletion before the optional remote deletion.
      try {
        await deleteRepository(repo.id, deleteOptClearGit, repo.local_path);
      } catch (err) {
        addToast(centerErrorMessage(err) ?? $tStore('toast.repoDeleteFailed' as any).replace('{0}', name).replace('{1}', String(err)), 'error');
        return;
      }
      if (deleteOptGitHub && $pat && repo.github_name && repo.github_name.includes('/')) {
        try {
          const { owner, repo: repoName } = splitRepoFullName(repo.github_name);
          await deleteRepoOnGitHub($pat, owner, repoName);
        } catch (err: any) {
          addToast($tStore('toast.githubDeleteFailed' as any).replace('{0}', String(err?.message ?? err)), 'error');
        }
      }
      addToast($tStore('toast.repoDeleted' as any).replace('{0}', name), 'success');
      // 3) Refresh + navigate back
      await loadAllRepos();
      currentScreen.set({ name: 'dashboard' });
    } finally {
      deleting = false;
      showDeleteConfirm = false;
    }
  }

  $effect(() => {
    if (repo && repo.local_path) {
      getRepoStatsSummary(repo.id).then(s => { repoSummary = s; }).catch(() => { repoSummary = null; });
    } else {
      repoSummary = null;
    }
  });

</script>

<div class="repo-detail">
  {#if !repo}
    <EmptyState icon="📂" title={$tStore('repoDetail.notFound')} hint={$tStore('repoDetail.notFoundHint')} />
  {:else}
    <!-- Sticky header (C-variant: 2-row compact, no back-btn, no top-right badges) -->
    <div class="sticky-header">
      <h2 class="repo-name">
        {#if editingName && isLocalOnly}
          <input
            class="repo-name-input"
            type="text"
            bind:value={editNameValue}
            onkeydown={(e) => { if (e.key === 'Enter') saveEditName(); if (e.key === 'Escape') cancelEditName(); }}
            onblur={saveEditName}
            use:autoFocus
          />
        {:else if isLocalOnly}
          <button class="ghost repo-name-btn" onclick={startEditName} title={$tStore('repo.editName' as any)}>
            {getDisplayName(repo)}
          </button>
        {:else if repo.github_url}
          <a href={repo.github_url} target="_blank" title={$tStore('repoDetail.openOnGitHub')}>{getDisplayName(repo)}</a>
        {:else}
          {getDisplayName(repo)}
        {/if}
      </h2>

      {#if renames.length > 0}
        <div class="rename-history">
          {#each renames as r (r.id)}
            <div class="rename-entry">
              {$tStore('repo.renameHistoryPrev' as any)} <code>{r.old_canonical}</code> ({fmtRenameDate(r.renamed_at)})
            </div>
          {/each}
        </div>
      {/if}

      <!-- Row 1: lang + last-pushed + path + folder-btn, action прижата вправо -->
      <div class="meta-row">
        {#if repo.language}
          <span class="lang-badge">{repo.language}</span>
        {/if}
        <span class="meta-text">{$tStore('repoDetail.labelLastPushed')}: {formatDate(repo.last_pushed_at)}</span>
        <span class="meta-dot">·</span>
        {#if repo.local_path}
          <!-- T-000236: read-only path field with the folder button flush against it. -->
          <div class="path-group">
            <input type="text" class="path-field" readonly value={repo.local_path} title={repo.local_path} />
            <button class="path-pick" onclick={handleSetLocalPath} type="button" title={$tStore('repo.localPathSet' as any)}>…</button>
          </div>
        {:else}
          <span class="local-path warn">⚠ {$tStore('repo.localPathNotFound' as any)}</span>
          <button class="ghost mini" onclick={handleSetLocalPath} type="button">{$tStore('repo.localPathSet' as any)}</button>
        {/if}
        <button class="sync-btn row-action" onclick={handleSyncRepo} type="button" disabled={syncBusy}
          title={syncingRepo === repo.id ? $tStore(`sync.stage.${syncStage}`) : syncButtonLabel}>
          <span class="btn-icon">🔄</span>
          <span class="btn-label">{syncButtonLabel}</span>
        </button>
        <button class="init-docs-btn row-action" onclick={handleInitDocs} type="button" title={$tStore('repo.initDocsButton' as any)}>
          <span class="btn-icon">📚</span>
          <span class="btn-label">{$tStore('repo.initDocsButton' as any)}</span>
        </button>
        {#if canUntrack}
          <button class="untrack-gitignored-btn row-action" onclick={() => (showUntrackDialog = true)} type="button" title={$tStore('repo.untrackGitignoredButton' as any)}>
            <span class="btn-icon">🧹</span>
            <span class="btn-label">{$tStore('repo.untrackGitignoredButton' as any)}</span>
          </button>
        {/if}
      </div>

      <!-- Row 2: editable chips (Project / Role / Шаблон), Delete прижат вправо -->
      <div class="chips-row">
        {#if isContributor || repo.role === 'center'}
          <!-- Frame 5: the owner sets project and role; read-only here. -->
          <div class="chip ro" title={repo.role === 'center' ? undefined : $tStore('shared.readOnlyHint' as any)}>
            <span class="chip-label">{$tStore('repoDetail.labelProject' as any)}:</span>
            <span class="chip-value">{$projects.find((p) => p.id === repo.project_id)?.name ?? $tStore('repoDetail.unassigned')}</span>
          </div>

          <div class="chip ro" title={repo.role === 'center' ? undefined : $tStore('shared.readOnlyHint' as any)}>
            <span class="chip-label">{$tStore('repoDetail.labelRole' as any)}:</span>
            <span class="chip-value">{getRoleLabel((repo.role ?? 'other') as Role)}</span>
          </div>
        {:else}
          <div class="chip">
            <span class="chip-label">{$tStore('repoDetail.labelProject' as any)}:</span>
            <select class="chip-select" value={repo.project_id ?? ''} onchange={handleProjectChange} title={$tStore('repoDetail.assignToProject')}>
              <option value="">{$tStore('repoDetail.unassigned')}</option>
              {#each $projects as project (project.id)}
                <option value={project.id}>{project.name}</option>
              {/each}
            </select>
          </div>

          <div class="chip">
            <span class="chip-label">{$tStore('repoDetail.labelRole' as any)}:</span>
            <select class="chip-select" value={repo.role ?? 'other'} onchange={handleRoleChange} title={$tStore('repoDetail.setRole')}>
              {#each roles as [key, label] (key)}
                <option value={key}>{label}</option>
              {/each}
            </select>
          </div>
        {/if}

        {#if !isContributor}
          <div class="chip">
            <span class="chip-label">{$tStore('repo.deployTarget' as any)}:</span>
            <select class="chip-select" value={repo.deploy_target ?? ''} onchange={handleDeployTargetChange}>
              <option value="">{$tStore('repo.deployTargetNone' as any)}</option>
              {#each deployTargetOptions as lang (lang)}
                <option value={lang}>{lang}</option>
              {/each}
            </select>
          </div>
        {/if}

        <div class="chip">
          <span class="chip-label">{isContributor ? $tStore('shared.myBranchLabel' as any) : $tStore('repoDetail.labelAutocommit' as any)}:</span>
          <input
            class="chip-input"
            type="text"
            list="autocommit-branch-list"
            value={autocommitBranch}
            onchange={handleAutocommitBranchChange}
            placeholder={$tStore('repoDetail.autocommitPlaceholder' as any)}
            title={isContributor && !autocommitPaused ? $tStore('shared.myBranchHint') : autocommitTitle}
          />
          {#if branches.length > 0}
            <datalist id="autocommit-branch-list">
              {#each branches as b (b.name)}
                <option value={b.name}>{b.isDefault ? `${b.name} (default)` : ''}</option>
              {/each}
            </datalist>
          {/if}
        </div>

        {#if showSharedToggle}
          <!-- One instance per repo: an in-flight check of the previous repo
               cannot open its dialog on this one. -->
          {#key repo.id}
            <SharedModeChip
              repoId={repo.id}
              repoName={getDisplayName(repo)}
              githubName={repo.github_name}
              devBranch={autocommitBranch}
              checked={sharedState?.shared_mode ?? false}
              onPreflightErrors={(m) => (preflightErrors = m)}
              onChanged={handleSharedChanged}
            />
          {/key}
        {/if}

        {#if myBand}
          <div class="chip ro" title={$tStore('shared.myBandsHint' as any)}>
            <span class="chip-label">{$tStore('shared.myBandsLabel' as any)}:</span>
            <span class="chip-value mono">{myBand}</span>
          </div>
        {/if}

        {#if repo.role !== 'center'}
        <button class="delete-repo-btn row-action" onclick={openDeleteDialog} type="button" disabled={deleting} title={$tStore('repo.deleteButton' as any)}>
          <span class="btn-icon">🗑</span>
          <span class="btn-label">{$tStore('repo.deleteButton' as any)}</span>
        </button>
        {/if}
      </div>

      {#each preflightErrors as msg (msg)}
        <div class="shared-note error">
          <span aria-hidden="true">✕</span>
          <span>{msg}</span>
        </div>
      {/each}

      {#if sharedState && isShared}
        <SharedStatusLine
          repoId={repo.id}
          shared={sharedState}
          ownerLogin={structure?.main.login ?? null}
          {holds}
          onRefresh={handleSharedChanged}
        />
        {#if autoSyncHint}
          <div class="shared-note muted">
            <span>{$tStore('shared.autoSyncOff' as any)}</span>
            {#if autoSyncHint.projectId !== null}
              <button type="button" class="shared-note-btn" onclick={handleEnableAutoSync} disabled={enablingAutoSync}>
                {$tStore('shared.autoSyncEnable' as any)}
              </button>
            {/if}
          </div>
        {/if}
        {#if isOwnerInstall && requestCount > 0}
          <button type="button" class="shared-note requests" onclick={() => (activeTab = 'participants')} title={$tStore('shared.requestsWaitingHint' as any)}>
            {$tStore(requestsWaitingKey(requestCount, $locale) as any).replace('{0}', String(requestCount))}
          </button>
        {/if}
      {/if}
    </div>

    <!-- F-021: Tabs navigation. Order: Bugs → Tasks → Secrets → Stats (B-003). -->
    <div class="tabs-nav">
      <button
        class="tab-btn"
        class:active={activeTab === 'bugs'}
        onclick={() => (activeTab = 'bugs')}
        type="button"
      >{$tStore('repo.tabBugs' as any)}</button>
      <button
        class="tab-btn"
        class:active={activeTab === 'tasks'}
        onclick={() => (activeTab = 'tasks')}
        type="button"
      >{$tStore('tasks.tabTitle' as any)}</button>
      <button
        class="tab-btn"
        class:active={activeTab === 'done'}
        onclick={() => (activeTab = 'done')}
        type="button"
      >{$tStore('done.tabTitle' as any)}</button>
      <button
        class="tab-btn"
        class:active={activeTab === 'changelog'}
        onclick={() => (activeTab = 'changelog')}
        type="button"
      >{$tStore('repo.tabChangelog' as any)}</button>
      {#if isShared}
        <button
          class="tab-btn"
          class:active={activeTab === 'participants'}
          onclick={() => (activeTab = 'participants')}
          type="button"
        >{$tStore('shared.tabParticipants' as any).replace('{0}', structureError || requestsError ? '—' : structureLoaded && sharedDataRepoId === repo.id ? String(participantRows.length) : '…')}</button>
      {/if}
      {#if !isContributor}
        <button
          class="tab-btn"
          class:active={activeTab === 'deploy'}
          onclick={() => (activeTab = 'deploy')}
          type="button"
        >{$tStore('repo.tabDeploy' as any)}</button>
        <button
          class="tab-btn"
          class:active={activeTab === 'secrets'}
          onclick={() => (activeTab = 'secrets')}
          type="button"
        >{$tStore('repo.tabSecrets' as any)}</button>
      {/if}
      <button
        class="tab-btn"
        class:active={activeTab === 'stats'}
        onclick={() => (activeTab = 'stats')}
        type="button"
      >{$tStore('repo.tabStats' as any)}</button>
    </div>

    {#if activeTab === 'secrets'}
      <!-- Secrets panel — renamed from "Overview" (tab held only this). -->
      {#if repo.github_name && $pat}
        <div class="secrets-wrapper">
          <!-- B-000025: SecretsPanel keeps per-repo bulk-paste drafts internally
               (module-level map keyed by repoFullName), so no remount is needed —
               switching repos restores the previous draft instead of wiping it. -->
          <SecretsPanel repoFullName={repo.github_name} collapsible={false} />
        </div>
      {/if}
    {:else if activeTab === 'bugs'}
      {#if repo.local_path}
        <BugNotes repoRole={repo.role ?? 'other'} />
      {:else}
        <div class="bugs-blocked">
          <p>{$tStore('repo.bugsBlocked' as any)}</p>
        </div>
      {/if}
    {:else if activeTab === 'tasks'}
      {#if repo.local_path}
        <TasksTab repoId={repo.id} />
      {:else}
        <div class="bugs-blocked">
          <p>{$tStore('repo.bugsBlocked' as any)}</p>
        </div>
      {/if}
    {:else if activeTab === 'done'}
      {#if repo.local_path}
        <DoneTab repoId={repo.id} />
      {:else}
        <div class="bugs-blocked">
          <p>{$tStore('repo.bugsBlocked' as any)}</p>
        </div>
      {/if}
    {:else if activeTab === 'changelog'}
      {#if repo.local_path}
        <RepoChangelogTab repoId={repo.id} />
      {:else}
        <div class="bugs-blocked">
          <p>{$tStore('repo.bugsBlocked' as any)}</p>
        </div>
      {/if}
    {:else if activeTab === 'participants'}
      {#if structureError}<p role="status">{$tStore('shared.structureFailed').replace('{0}', structureError)}</p>{/if}
      {#if requestsError}<p role="status">{$tStore('shared.requestsFailed').replace('{0}', requestsError)}</p>{/if}
      <ParticipantsTab
        repoId={repo.id}
        rows={participantRows}
        loading={!structureError && (!structureLoaded || (!requestsError && sharedDataRepoId !== repo.id))}
        readFailed={Boolean(structureError || requestsError)}
        {isOwnerInstall}
        {approving}
        onApprove={handleApprove}
        activity={activityMap}
        {chronology}
        onMembersChanged={handleSharedChanged}
      />
    {:else if activeTab === 'deploy'}
      {#if repo.github_name && repo.deploy_target}
        <div class="deploy-wrapper">
          {#key repo.id}
            <!-- B-000006: DeployScreen drill-down state (viewMode='detail',
                 selectedDeployEnvId) lives in component-local state. Without a
                 `key` on repo.id the component is reused on repo switch, so a
                 drill-down opened on Repo A keeps rendering Repo A's env after
                 the user clicks Repo B in the sidebar. Keying forces remount.
                 B-000008: parent `.repo-detail` is overflow:hidden, so the
                 Deploy tab needs its own scroll container (mirrors the
                 `.secrets-wrapper` / `.stats-section` pattern). Without this
                 wrapper, many secrets/envs are clipped below the viewport. -->
            <DeployScreen />
          {/key}
        </div>
      {:else}
        <div class="bugs-blocked">
          <p>{$tStore('repo.deployBlocked' as any)}</p>
        </div>
      {/if}
    {:else if activeTab === 'stats'}
      {#if repo.local_path}
        <div class="stats-section">
          <div class="stats-header">
            <span class="stats-title">{$tStore('stats.title' as any)}</span>
          </div>
          <StatsSummary summary={repoSummary} scope="repo" />
          <RecentActivityFeed scope="repo" scopeId={repo.id} />
        </div>
      {:else}
        <div class="bugs-blocked">
          <p>{$tStore('repo.bugsBlocked' as any)}</p>
        </div>
      {/if}
    {/if}

  {/if}
</div>

{#if showDeleteConfirm && repo}
  <ConfirmDialog
    title={$tStore('repo.deleteConfirmTitle' as any).replace('{0}', getDisplayName(repo))}
    message={$tStore('repo.deleteConfirmMessage' as any)}
    onConfirm={handleDeleteRepo}
    onCancel={() => (showDeleteConfirm = false)}
  >
    <div class="delete-options">
      <label class="opt disabled-opt">
        <input type="checkbox" checked disabled />
        {$tStore('repo.deleteOptFromApp' as any)}
      </label>
      <label class="opt">
        <input type="checkbox" bind:checked={deleteOptGitHub} disabled={!$pat} />
        {$tStore('repo.deleteOptFromGitHub' as any)}
        <span class="opt-warn">({$tStore('repo.deleteOptGitHubWarning' as any)})</span>
      </label>
      <label class="opt" class:disabled-opt={!repo.local_path}>
        <input type="checkbox" bind:checked={deleteOptClearGit} disabled={!repo.local_path} />
        {$tStore('repo.deleteOptClearGit' as any)}
      </label>
      <div class="confirm-type">
        <div class="confirm-type-label">
          {$tStore('repo.deleteTypeName' as any).replace('{0}', getDisplayName(repo))}
        </div>
        <input
          class="confirm-type-input"
          type="text"
          bind:value={deleteTypedName}
          placeholder={$tStore('repo.deleteTypePlaceholder' as any)}
        />
      </div>
    </div>
  </ConfirmDialog>
{/if}

{#if cloneFlow && cloneFlow.dialog}
  <!-- F-000045: a GitHub repo without a local folder — clone it into a folder
       the user picks. The captured `cloneFlow` (not the live selection) drives
       the dialog and the run, so a repo switch under an open dialog changes
       nothing. -->
  <ConfirmDialog
    title={$tStore('repo.cloneConfirmTitle' as any).replace('{0}', cloneFlow.name)}
    message={$tStore('repo.cloneConfirmMessage' as any).replace('{0}', cloneFlow.name)}
    onConfirm={handleCloneConfirm}
    onCancel={handleCloneCancel}
  />
{/if}

{#if showUntrackDialog && repo}
  <UntrackGitignoredDialog
    repositoryId={repo.id}
    onClose={() => (showUntrackDialog = false)}
  />
{/if}

<style>
  .repo-detail {
    height: 100%;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  /* F-021: tabs nav */
  .tabs-nav {
    display: flex;
    gap: 0;
    padding: 0 24px;
    border-bottom: 1px solid var(--border);
    background: var(--bg);
    flex-shrink: 0;
  }
  .tab-btn {
    padding: 8px 16px;
    font-size: 12px;
    color: var(--text-muted);
    background: transparent;
    border: none;
    border-bottom: 2px solid transparent;
    cursor: pointer;
    transition: color 0.15s, border-color 0.15s;
  }
  .tab-btn:hover {
    color: var(--text);
  }
  .tab-btn.active {
    color: var(--accent);
    border-bottom-color: var(--accent);
  }

  .sticky-header {
    flex-shrink: 0;
    padding: 12px 24px;
    container-type: inline-size;
    container-name: repo-header;
    border-bottom: 1px solid var(--border);
    background-color: var(--bg);
  }

  .repo-name {
    font-size: 18px;
    font-weight: 700;
    margin: 0 0 4px 0;
  }

  .repo-name a {
    color: var(--accent);
    text-decoration: none;
  }

  .repo-name a:hover {
    text-decoration: underline;
  }
  .repo-name-btn {
    background: none;
    border: none;
    padding: 0;
    margin: 0;
    font-size: 18px;
    font-weight: 700;
    color: var(--text);
    cursor: pointer;
    text-align: left;
  }
  .repo-name-btn:hover { color: var(--accent); }
  .repo-name-input {
    font-size: 18px;
    font-weight: 700;
    padding: 2px 6px;
    background: var(--bg);
    color: var(--text);
    border: 1px solid var(--accent);
    border-radius: 4px;
  }

  .rename-history {
    margin: 4px 0 8px;
    padding: 0 0 0 4px;
  }
  .rename-entry {
    font-size: 11px;
    color: var(--text-muted);
    line-height: 1.5;
  }
  .rename-entry code {
    font-family: monospace;
    color: var(--text);
    background: var(--surface);
    padding: 0 5px;
    border-radius: 3px;
    font-size: 11px;
  }

  .meta-row {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    font-size: 12px;
    margin-top: 4px;
  }

  .meta-text {
    color: var(--text-muted);
  }

  .meta-dot {
    color: var(--text-muted);
    opacity: 0.5;
  }

  .lang-badge {
    font-size: 11px;
    padding: 1px 7px;
    border-radius: 10px;
    background-color: var(--surface);
    border: 1px solid var(--border);
    color: var(--text-muted);
  }

  .chips-row {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    font-size: 12px;
    padding-top: 6px;
  }

  .chip {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 2px 10px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 14px;
    transition: border-color 150ms, background 150ms;
    white-space: nowrap;
    flex-shrink: 0;
  }
  .chip:hover { border-color: var(--accent); background: var(--surface-hover); }
  .chip-label {
    color: var(--text-muted);
    font-size: 11px;
    white-space: nowrap;
  }
  .chip-select {
    background: transparent;
    color: var(--text);
    border: 0;
    font-size: 12px;
    font-weight: 500;
    cursor: pointer;
    padding: 2px 0;
    font-family: inherit;
    outline: none;
  }
  /* T-000137: auto-commit branch text input, styled to sit inside a chip. */
  .chip-input {
    background: transparent;
    color: var(--text);
    border: 0;
    font-size: 12px;
    font-weight: 500;
    padding: 2px 0;
    font-family: inherit;
    outline: none;
    width: 96px;
  }
  .chip-input::placeholder {
    color: var(--text-muted);
    font-weight: 400;
  }

  /* F-000044 frame 5: contributor's read-only chips (dashed border, no arrow). */
  .chip.ro,
  .chip.ro:hover {
    border-style: dashed;
    background: var(--surface);
    border-color: var(--border);
    cursor: default;
  }
  .chip-value {
    color: var(--text);
    font-size: 12px;
    font-weight: 500;
  }
  .chip-value.mono {
    font-family: monospace;
  }

  .row-action {
    margin-left: auto;
    flex-shrink: 0;
    display: inline-flex;
    align-items: center;
    gap: 5px;
  }
  .btn-icon { line-height: 1; }
  .btn-label { white-space: nowrap; }

  /* Adaptive collapse: hide button labels when header gets narrow.
     Threshold tuned so icons appear before the row would wrap. */
  @container repo-header (max-width: 760px) {
    .row-action .btn-label { display: none; }
    .row-action { padding: 4px 8px; }
  }

  .local-path {
    font-size: 11px;
    font-family: monospace;
    min-width: 0;
  }

  /* T-000236: path field + folder button as one input-group. B-000015: the group
     takes a zero flex-basis so a deeply nested path shrinks (ellipsis) instead of
     pushing the row-action buttons onto the next line; flex-grow stretches it
     over all the free space up to them. Full path is in the `title`. */
  .path-group {
    display: flex;
    align-items: stretch;
    flex: 1 1 0;
    min-width: 8rem;
  }
  .path-field {
    flex: 1 1 auto;
    min-width: 0;
    width: auto;
    font-size: 11px;
    font-family: monospace;
    padding: 2px 8px;
    text-overflow: ellipsis;
    border-radius: var(--radius) 0 0 var(--radius);
    cursor: default;
  }
  .path-pick {
    flex-shrink: 0;
    font-size: 11px;
    font-weight: 700;
    padding: 2px 10px;
    margin-left: -1px;
    border-radius: 0 var(--radius) var(--radius) 0;
    background-color: var(--accent);
    border-color: var(--accent);
    color: #fff;
  }
  .path-pick:hover:not(:disabled) {
    background-color: var(--accent-hover);
    border-color: var(--accent-hover);
  }

  .local-path.warn {
    color: #f59e0b;
  }

  /* F-000044: extra header lines of a shared repo (same rhythm as the status line). */
  .shared-note {
    font-size: 12px;
    padding-top: 4px;
    display: flex;
    gap: 6px;
    align-items: baseline;
    line-height: 1.4;
  }
  .shared-note.error { color: var(--danger); }
  .shared-note.muted { color: var(--text-muted); }
  .shared-note.requests {
    background: none;
    border: none;
    padding: 4px 0 0;
    color: var(--toast-warning);
    cursor: pointer;
    text-align: left;
  }
  .shared-note.requests:hover { text-decoration: underline; }
  .shared-note-btn {
    font-size: 11px;
    padding: 0 8px;
    border-radius: 4px;
    border: 1px solid var(--accent);
    background: transparent;
    color: var(--accent);
    cursor: pointer;
  }
  .shared-note-btn:hover:not(:disabled) { background: var(--accent); color: white; }
  .shared-note-btn:disabled { opacity: 0.5; cursor: wait; }

  .mini {
    font-size: 10px;
    padding: 1px 5px;
  }

  .bugs-blocked {
    padding: 16px;
    text-align: center;
    color: var(--text-muted);
    font-size: 13px;
    border: 1px dashed var(--border);
    border-radius: 6px;
  }

  .secrets-wrapper {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 0 24px;
    /* T-000129 follow-up: flex column so SecretsPanel's `flex: 1` cascade
       reaches the bulk-paste textarea. Without this the .secrets-section.flat
       child has no flex parent, so its `flex: 1` is silently ignored and the
       textarea stays at rows="4". */
    display: flex;
    flex-direction: column;
  }

  /* B-000008: same overflow-scroll pattern as .secrets-wrapper / .stats-section.
     DeployDetail with many secrets needs its own scroll container — parent
     .repo-detail is overflow:hidden, so without this the bottom of the list
     is clipped below the viewport and the user can't scroll to see it. */
  .deploy-wrapper {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
  }

  .stats-section {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    border-bottom: 1px solid var(--border);
    padding: 6px 24px;
  }

  .stats-header {
    display: flex;
    align-items: center;
    gap: 12px;
    margin-bottom: 6px;
  }

  .stats-title {
    font-size: 13px;
    font-weight: 600;
    color: var(--text);
  }

  .sync-btn,
  .init-docs-btn {
    font-size: 11px;
    padding: 2px 10px;
    border-radius: 4px;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--text);
    cursor: pointer;
    white-space: nowrap;
  }
  .sync-btn:hover:not(:disabled),
  .init-docs-btn:hover { background: var(--surface); border-color: var(--accent); }

  .init-docs-btn { margin-left: 4px; }

  .untrack-gitignored-btn {
    /* Sits immediately to the right of init-docs in meta-row. Init-docs has the
       row-action margin-left: auto and anchors the pair to the right edge;
       untrack overrides to a small fixed gap so it doesn't compete for auto. */
    margin-left: 4px;
    font-size: 11px;
    padding: 2px 10px;
    border-radius: 4px;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--text);
    cursor: pointer;
    white-space: nowrap;
  }
  .untrack-gitignored-btn:hover { background: var(--surface); border-color: var(--accent); }

  .delete-repo-btn {
    font-size: 11px;
    padding: 2px 8px;
    color: var(--danger, #ef4444);
    background: transparent;
    border: 1px solid transparent;
    border-radius: 4px;
    cursor: pointer;
    white-space: nowrap;
    transition: border-color 150ms;
  }
  .delete-repo-btn:hover:not(:disabled) {
    border-color: var(--danger, #ef4444);
  }
  .delete-repo-btn:disabled {
    opacity: 0.3;
    cursor: not-allowed;
  }

  .delete-options {
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin: 12px 0;
  }

  .opt {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 13px;
    cursor: pointer;
    padding: 4px 0;
  }

  .opt.disabled-opt {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .opt-warn {
    font-size: 11px;
    color: var(--text-muted);
    margin-left: 4px;
  }

  .confirm-type {
    margin-top: 8px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .confirm-type-label {
    font-size: 12px;
    color: var(--text-muted);
  }

  .confirm-type-input {
    padding: 6px 8px;
    font-size: 13px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 4px;
    color: var(--text);
    font-family: monospace;
  }
</style>
