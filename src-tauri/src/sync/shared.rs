// F-000044 / T-000220: the sync of a shared repo (contributor mode).
//
// A repo is *shared* when the owner switched shared mode on (this install is
// "main") or when it carries a trusted `.sdh/project.json` of somebody else's
// project (this install is a "contributor", or a "pending" helper whose join
// request is not approved yet). `run_project_sync_in` drives two phases:
//
// * `run_phase_a` (before the skeleton writes): per shared repo register the
//   merge driver, `git fetch origin`, settle the role, fast-forward the
//   recipient branches, then the `import_incoming` hook (T-000221).
// * `SharedSync::finish` (after the other steps): write the structure / the
//   join request, commit the shared files into the current branch (pathspec
//   commit) and into the other recipient branches (plumbing, per-file 3-way
//   merge by id), push, and settle the repo status.
//
// Everything here refuses `master` / `main` through the `git_sync` layer.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod activation_retry;
mod maintenance;
pub(super) mod req_lanes;
#[cfg(test)]
pub(crate) use maintenance::maintain_chronology;
#[cfg(test)]
pub(super) use maintenance::queue_approval as fixture_queue_chronology_approval;
#[cfg(test)]
pub(super) use maintenance::{
    fixture_maintain_at_version, fixture_maintenance_trace, fixture_maintenance_with_fetch,
    fixture_writer_version_guard,
};
pub(crate) use maintenance::{
    maintenance_candidates, maintenance_status, run_chronology_attempt, ChronologyAttempt,
    ChronologyStatus,
};
mod edit_history;
mod shortcuts;

use crate::db::AppDb;
use crate::git_ops::{
    commit_paths, commit_paths_index_only, current_branch, is_git_repo, list_markers_in_rev,
    spawn_cmd, CommitOutcome, GitBinary,
};
use crate::git_sync::{
    self, BranchCommit, FfOutcome, FileChange, FileContent, MergeAttempt, PushOutcome, RestoreState,
};
use crate::merge_driver::register_merge_driver;
use crate::models::{
    sync::lookup, AdminCheck, IgnoreLine, ParticipantActivity, RepoSharedState, Repository,
    SharedDisableResult, SharedMergeResult, SharedPreflight, SyncIssue, SyncIssueCode as Code,
};
use crate::sync::autocommit::{
    CROSS_REPO_DIRS, MANAGED_ROOT_FILES, SDH_COMMIT_EMAIL, SDH_COMMIT_NAME,
};
use crate::sync::edit_clocks;
use crate::sync::edit_clocks::{
    COMPACT_CHRONOLOGY_VERSION, PROTOCOL_PATH, RECOVERED_CHRONOLOGY_VERSION,
};
use crate::sync::merge_by_id::{
    has_stale_remote_state, kind_for_path, merge_shared_bytes, merge_shared_file_clocked,
    merge_shared_file_with_ancestors, MergeError,
};
use crate::sync::shared_structure::{
    self as ss, ApproveJoinResult, DiscoverOutcome, JoinRequest, ProjectStructure, Role,
    REQUESTS_REL_DIR, STRUCTURE_REL_PATH,
};

const REMOTE: &str = "origin";

/// Subject of the commit that deletes `.sdh/` from a branch (switch-off). It counts
/// as one of our own commits wherever the sync judges a branch.
const REMOVAL_SUBJECT: &str = "chore(sdh-sync): remove shared project structure";

/// T-000241: subjects of the proposal channel's commits — a contributor's
/// proposal upload and the owner's receipt write. Both count as our own
/// commits wherever the sync judges a branch, like the two above.
const PROPOSAL_SUBJECT: &str = "chore(sdh-sync): rule proposals";
const DECISION_SUBJECT: &str = "chore(sdh-sync): rule decisions";
const ACTIVATION_SUBJECT: &str = "chore(sdh-sync): activate UTC chronology";
const HISTORY_REPAIR_SUBJECT: &str = "fix(sdh-sync): recover shared edit chronology";

/// How often a repo that is not (yet) known to be shared is probed with a
/// `git fetch` to see whether its owner switched sharing on.
const PROBE_INTERVAL: Duration = Duration::from_secs(10 * 60);

// ---------------------------------------------------------------------------
// Statuses
// ---------------------------------------------------------------------------

/// Status of a shared repo. The declaration order is the priority order: the
/// first variant that applies wins (`shared_untrusted` > fetch / push failed >
/// push rejected > stale remote file > needs manual merge > dev checked out
/// elsewhere > no own branch > pending approval).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SharedStatus {
    Untrusted,
    FetchFailed,
    PushFailed,
    PushRejected,
    /// T-000260: the remote tip restores shared-file content the shared
    /// timeline already superseded. Refusing, not merging — and the UI must
    /// not offer the Merge button, which would install the stale bytes.
    /// A publishing role repairs it with a detached commit on the remote
    /// tip; a pending / merge-only install waits for the publisher.
    RemoteFileStale,
    NeedsManualMerge,
    /// T-000241: the proposal channel's transport needs the dev branch, and
    /// dev is checked out in ANOTHER worktree — its files cannot be written
    /// here. Retried on the next pass; cleared when the checkout frees.
    Blocked,
    NoOwnBranch,
    PendingApproval,
    /// Only ever alone: the repo is not processed at all.
    NoLogin,
}

impl SharedStatus {
    /// The code stored in `repositories.shared_status`.
    pub fn as_str(&self) -> &'static str {
        match self {
            SharedStatus::Untrusted => "shared_untrusted",
            SharedStatus::FetchFailed => "fetch_failed",
            SharedStatus::PushFailed => "push_failed",
            SharedStatus::PushRejected => "push_rejected",
            SharedStatus::RemoteFileStale => "remote_file_stale",
            SharedStatus::NeedsManualMerge => "needs_manual_merge",
            SharedStatus::Blocked => "shared_blocked",
            SharedStatus::NoOwnBranch => "no_own_branch",
            SharedStatus::PendingApproval => "pending_approval",
            SharedStatus::NoLogin => "shared_no_login",
        }
    }

    fn issue_code(&self) -> Code {
        match self {
            SharedStatus::Untrusted => Code::SharedUntrusted,
            SharedStatus::FetchFailed => Code::SharedFetchFailed,
            SharedStatus::PushFailed => Code::SharedPushFailed,
            SharedStatus::PushRejected => Code::SharedPushRejected,
            SharedStatus::RemoteFileStale => Code::SharedRemoteFileStale,
            SharedStatus::NeedsManualMerge => Code::SharedNeedsManualMerge,
            SharedStatus::Blocked => Code::SharedNeedsManualMerge,
            SharedStatus::NoOwnBranch => Code::SharedNoOwnBranch,
            SharedStatus::PendingApproval => Code::SharedPendingApproval,
            SharedStatus::NoLogin => Code::SharedNoLogin,
        }
    }
}

#[derive(Debug, Clone)]
struct StatusNote {
    status: SharedStatus,
    detail: String,
    /// `NeedsManualMerge` only: the diverged branch and whether it is checked
    /// out here (drives the Merge button of the UI).
    diverged: Option<(String, bool)>,
    /// `PushRejected` only: the branch the push was refused on.
    rejected_branch: Option<String>,
    /// A coded detail for the UI that replaces the human `detail`
    /// (`Untrusted` with a dev-branch-changed reason).
    ui: Option<String>,
}

impl StatusNote {
    /// The detail stored next to the status code for the UI
    /// (`repositories.shared_import.status_detail`, see
    /// `AppDb::set_shared_status_with_detail`).
    ///
    /// * `needs_manual_merge`: `{"branch":"dev","current":true}`
    /// * `push_rejected`: `{"branch":"dev","message":"<git message>"}`
    /// * the others: the plain reason / message, if any.
    fn ui_detail(&self) -> Option<String> {
        if let Some(ui) = &self.ui {
            return Some(ui.clone());
        }
        if let Some((branch, current)) = &self.diverged {
            return Some(serde_json::json!({ "branch": branch, "current": current }).to_string());
        }
        if let Some(branch) = &self.rejected_branch {
            return Some(
                serde_json::json!({ "branch": branch, "message": self.detail.trim() }).to_string(),
            );
        }
        let d = self.detail.trim();
        (!d.is_empty()).then(|| d.to_string())
    }

    /// Among notes of one status the one the UI should show: a diverged
    /// current branch (it has the Merge button) comes first.
    fn rank(&self) -> (SharedStatus, bool) {
        let current = self.diverged.as_ref().is_some_and(|(_, c)| *c);
        (self.status, !current)
    }
}

/// What a shared pass reports back to the project sync.
#[derive(Debug, Default)]
pub struct SharedOutcome {
    pub issues: Vec<SyncIssue>,
    /// Display names of repos that received an SDH commit this pass.
    pub committed: Vec<String>,
    retry_rule_delivery: bool,
    requested_activation: Option<Result<ActivationOutcome, String>>,
}

// ---------------------------------------------------------------------------
// Is a repo shared? Managed blocks (spec R10)
// ---------------------------------------------------------------------------

/// A repo is shared when the owner's switch is on or this install has a cached
/// shared role for it (contributor / pending). The single answer used by every
/// caller (managed blocks, auto-commit, UI).
pub fn is_shared_state(state: &RepoSharedState) -> bool {
    state.shared_mode || state.shared_role.is_some()
}

pub fn is_shared_repo(db: &AppDb, repo_id: i64) -> bool {
    db.get_shared_state(repo_id)
        .map(|s| is_shared_state(&s))
        .unwrap_or(false)
}

/// T-000247 D4a: may THIS install's codex machinery delete stray top-level
/// entries of `root`'s `docs/codex/`? Deletion needs certainty, not a default:
/// `is_shared_repo` folds a DB error into `false`, which here would wrongly
/// read as "not shared — sweep away". A repo this install KNOWS to share only
/// lets its main sweep (a helper must never delete the owner's delivered
/// mirror); a checkout that merely LOOKS unshared — a fresh clone whose role
/// is not cached yet but that carries a published structure or a saved shared
/// pin — is not proof of non-shared either, so the sweep is refused until
/// discovery settles the state. `Err` propagates: callers treat a failed
/// verdict like a `false`, never a delete.
pub fn codex_sweep_allowed(db: &AppDb, repo: &Repository, root: &Path) -> Result<bool, String> {
    let state = db.get_shared_state(repo.id).map_err(|e| e.to_string())?;
    if is_shared_state(&state) {
        // The owner — `shared_mode` on, or the cached "main" role — may sweep;
        // contributor / pending helpers and any unrecognised role may not.
        return Ok(state.shared_mode || state.shared_role.as_deref() == Some("main"));
    }
    if root.join(STRUCTURE_REL_PATH).exists() {
        return Ok(false);
    }
    if ss::read_shared_import(db, repo.id)
        .pinned_dev_branch
        .is_some()
    {
        return Ok(false);
    }
    Ok(true)
}

/// T-000243 review (sixth pass): per-repo shared-lifecycle GENERATION.
/// In-memory on purpose: a pass never outlives its sync call, so the
/// counter needs no persistence (and no schema change). Keyed by
/// (repo_id, root) like the net/probe slots — test fixtures share repo ids.
/// Every lifecycle writer bumps it while holding `specs_policy_guard`; a
/// pass seals the generation that was current when its phase-A decisions
/// STARTED (before the shared-state read at the top of the repo loop), and
/// `finish` treats a mismatch as stale. A generation — not a state
/// snapshot — because lifecycle round trips (disable→re-enable) restore
/// identical state, and because the pass's decisions span phase A while
/// writers do not wait for the seal: a disable that completes between the
/// pass's discovery and its seal still bumps the counter the pass sealed.
fn lifecycle_generations() -> &'static Mutex<HashMap<(i64, String), u64>> {
    static G: OnceLock<Mutex<HashMap<(i64, String), u64>>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn lifecycle_generation(repo_id: i64, root: &Path) -> u64 {
    lifecycle_generations()
        .lock()
        .unwrap()
        .get(&(repo_id, root.to_string_lossy().into_owned()))
        .copied()
        .unwrap_or(0)
}

/// Bump the lifecycle generation of `repo_id` at `root`. Callers hold
/// `specs_policy_guard(repo_id)` — the bump must be atomic with `finish`'s
/// guarded freshness check, or a writer could land between the check and
/// the settlement.
fn bump_lifecycle_generation(repo_id: i64, root: &Path) {
    let key = (repo_id, root.to_string_lossy().into_owned());
    *lifecycle_generations()
        .lock()
        .unwrap()
        .entry(key)
        .or_insert(0) += 1;
    #[cfg(not(test))]
    crate::startup::wake_chronology();
}

/// T-000243 review (eighth pass): the freshness gate every phase-A
/// lifecycle mutation passes UNDER the guard before writing. `expected`
/// is the pass's capture (`gen0`) plus its own bumps so far — equality
/// means no foreign lifecycle landed after the observation that
/// justified this write; anything else means the write is obsolete and
/// is skipped entirely (the pass seals stale anyway).
fn lifecycle_is_current(repo_id: i64, root: &Path, expected: u64) -> bool {
    lifecycle_generation(repo_id, root) == expected
}

/// A pass's OWN lifecycle transition: guarded, freshness-checked, and —
/// on a real change — generation-bumped and counted as the pass's own
/// bump, which `seal_lifecycle_gen` subtracts again. `expected` is
/// `gen0 + own_bumps` at the call site.
fn pass_role_transition(pass: &mut RepoPass, db: &AppDb, role: Option<&str>, expected: u64) {
    let guard = specs_policy_guard(pass.repo.id);
    let _g = guard.lock().unwrap();
    pass_role_transition_locked(pass, db, role, expected);
}

/// Caller holds `specs_policy_guard(pass.repo.id)` — the locked half for
/// acceptance sections that already hold the guard across the observation
/// revalidation and the role write, so the two cannot be split by a
/// structure republish that leaves the generation unchanged (T-000243
/// review, eighteenth pass).
fn pass_role_transition_locked(pass: &mut RepoPass, db: &AppDb, role: Option<&str>, expected: u64) {
    if !lifecycle_is_current(pass.repo.id, &pass.root, expected) {
        return;
    }
    let cur = db
        .get_shared_state(pass.repo.id)
        .ok()
        .and_then(|s| s.shared_role);
    if cur.as_deref() == role {
        return;
    }
    let _ = db.set_shared_role(pass.repo.id, role);
    bump_lifecycle_generation(pass.repo.id, &pass.root);
    pass.own_bumps += 1;
}

/// The role+status cleanup that belongs to NO pass (the loop's stale-cache
/// cleanup, the `NotFound` cleanup): ONE guarded freshness decision for
/// both writes — an obsolete observation cannot erase a newer lifecycle.
/// Returns how many generation bumps it applied, so the caller can carry
/// the resulting expected generation forward (T-000243 review, ninth
/// pass — the same pass's pin cleanup must not invalidate itself).
fn foreign_state_cleanup(db: &AppDb, repo_id: i64, root: &Path, expected: u64) -> u64 {
    let guard = specs_policy_guard(repo_id);
    let _g = guard.lock().unwrap();
    foreign_state_cleanup_locked(db, repo_id, root, expected)
}

/// Caller holds `specs_policy_guard(repo_id)` — lets a caller pair the
/// freshness check with its own revalidation under ONE hold (T-000243
/// review, seventeenth pass).
fn foreign_state_cleanup_locked(db: &AppDb, repo_id: i64, root: &Path, expected: u64) -> u64 {
    if !lifecycle_is_current(repo_id, root, expected) {
        return 0;
    }
    let st = db.get_shared_state(repo_id).ok();
    let Some(st) = st else { return 0 };
    let mut bumps = 0;
    if st.shared_role.is_some() {
        let _ = db.set_shared_role(repo_id, None);
        bump_lifecycle_generation(repo_id, root);
        bumps += 1;
    }
    if st.shared_status.is_some() {
        let _ = db.set_shared_status(repo_id, None);
        bump_lifecycle_generation(repo_id, root);
        bumps += 1;
    }
    bumps
}

/// Rebind `local_path` atomically vs pass generation capture: the guard
/// covers read-old → write → bump-both, so a pass initializing
/// concurrently sees either the old binding with its pre-bump generation
/// (then goes stale on the bumps) or the new binding with the post-bump
/// one — never a new path under an old generation (T-000243 review,
/// eighth pass).
pub fn rebind_local_path(
    db: &AppDb,
    repo_id: i64,
    new_path: Option<&str>,
) -> Result<Repository, String> {
    let guard = specs_policy_guard(repo_id);
    let _g = guard.lock().unwrap();
    let before = db.get_repository(repo_id).ok().and_then(|r| r.local_path);
    let repo = db
        .set_repo_local_path(repo_id, new_path)
        .map_err(|e| e.to_string())?;
    for p in [before.as_deref(), repo.local_path.as_deref()]
        .into_iter()
        .flatten()
    {
        bump_lifecycle_generation(repo_id, Path::new(p));
    }
    if before != repo.local_path {
        super::topology::unavailable(db, repo_id, "source checkout binding changed")?;
        let mut import = ss::read_shared_import(db, repo_id);
        if import.last_probe_unix.take().is_some() {
            ss::write_shared_import(db, repo_id, &import)?;
        }
    }
    Ok(repo)
}

/// T-000243 review (eighteenth pass): the auto-commit branch IS the pass's
/// own branch (`own_branch_of`) — changing or clearing it mid-pass must
/// stale the pass, or phase B keeps committing and pushing to the branch
/// set the pass captured. Serialized under the policy guard and bumped on
/// the CURRENT binding like every other lifecycle writer.
pub fn set_autocommit_branch_guarded(
    db: &AppDb,
    repo_id: i64,
    branch: Option<&str>,
) -> Result<(), String> {
    let guard = specs_policy_guard(repo_id);
    let _g = guard.lock().unwrap();
    let before = db.get_autocommit_branch(repo_id).ok().flatten();
    db.set_autocommit_branch(repo_id, branch)
        .map_err(|e| e.to_string())?;
    let after = db.get_autocommit_branch(repo_id).ok().flatten();
    if before != after {
        if let Some(p) = db.get_repository(repo_id).ok().and_then(|r| r.local_path) {
            bump_lifecycle_generation(repo_id, Path::new(&p));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// T-000243: the per-repo `docs/superpowers/` policy
// ---------------------------------------------------------------------------

/// This install's own stored `share_specs` policy for `repo_id` (the owner's
/// checkbox; the default is share). What `build_structure` publishes and what
/// the pre-enable checks read — before a role exists, the owner's own stored
/// choice is the only policy there is.
fn own_share_specs(db: &AppDb, repo_id: i64) -> bool {
    db.get_shared_state(repo_id)
        .map(|s| s.share_specs)
        .unwrap_or(true)
}

/// T-000243 review: the per-repo guard that serializes a `share_specs` change
/// with the policy-sensitive work of the sync for the SAME repo. The setter
/// (`set_repo_share_specs`, an async Tauri command on another thread) takes it
/// while it reads the role, diagnoses and writes the flag; phase B holds it for
/// its whole policy section (the structure publish, the pathspecs and every
/// commit and push of that repo); the managed `.gitignore` render sites hold it
/// while they resolve the policy AND write the file; and every other writer of
/// the policy-bearing structure — `enable_shared_mode`, `approve_join_request`
/// and `disable_shared_mode` (it commits the deletion) — holds it across its
/// read→build→write sequence. Nothing inside a guard awaits or takes another
/// repo's guard, so the order cannot deadlock. Phase A is deliberately NOT
/// guarded: its `pass.share_specs` only steers the fast-forward / divergence
/// detection, and phase B resolves the policy again under the guard anyway.
pub(crate) fn specs_policy_guard(repo_id: i64) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<i64, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    // The registry lock is released before anybody waits on a repo guard.
    let mut m = map.lock().unwrap();
    m.entry(repo_id)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// The validated structure of the repo's work tree, if any: the same trusted
/// read (`read_structure_file`) that settles a helper's role.
/// `Ok(None)` = ABSENT (a repo that never carried a structure, or a legacy
/// one): the default policy applies. `Err` = PRESENT BUT UNUSABLE — malformed
/// JSON, a wrong field type, or a source this install does not trust.
/// T-000243 review: that case is never folded into a policy (and least of all
/// into the default `on`, which would publish specs on a guess) — the callers
/// surface it and block the policy-sensitive operation instead.
fn validated_structure_of(
    db: &AppDb,
    repo: &Repository,
) -> Result<Option<ProjectStructure>, String> {
    let (Some(path), Some(gh)) = (repo.local_path.as_deref(), repo.github_name.as_deref()) else {
        return Ok(None);
    };
    let admins = ss::AdminVerified::load(db);
    ss::read_structure_file(Path::new(path), gh, &admins)
}

/// The effective `docs/superpowers/` policy of one repo of this install,
/// resolved the way the spec fixes it: this install being the repo's owner
/// ("main") publishes its own stored setting; a contributor / pending helper
/// accepts the owner's flag for THIS repo from the same validated structure
/// that supplied its role — never from folder existence, `.gitignore`, or a
/// sibling repo of the project. `structure` is a validated structure the
/// caller already holds (the sync pass); `None` reads the work-tree file the
/// same validated way. `Ok(true)` is the answer only when the policy really
/// resolves to share: absent structure (or no GitHub name) is the legacy
/// default, while a structure that IS present but cannot be used is `Err` —
/// the caller must block the render / commit on it, not guess. Meaningful
/// only while the repo is shared.
pub fn effective_share_specs(
    db: &AppDb,
    repo: &Repository,
    structure: Option<&ProjectStructure>,
) -> Result<bool, String> {
    // T-000248 review: fail-closed — a DB error must not silently fall
    // through to the structure path and let a guess decide the policy.
    let state = db.get_shared_state(repo.id).map_err(|e| e.to_string())?;
    if state.shared_mode || state.shared_role.as_deref() == Some("main") {
        // This install is the repo's owner: its own setting is the policy.
        return Ok(state.share_specs);
    }
    let structure = match structure {
        Some(s) => Some(s.to_owned()),
        None => validated_structure_of(db, repo)?,
    };
    match (structure, repo.github_name.as_deref()) {
        (Some(s), Some(gh)) => Ok(ss::share_specs_for(&s, gh)),
        _ => Ok(true),
    }
}

/// T-000243 review (second pass): the authoritative structure a STANDALONE
/// render (the init-docs button, `init_docs_for_repo_in`) resolves a helper's
/// policy from — the same `discover_structure` the sync pass runs, so a
/// malformed / untrusted AUTHORITATIVE copy refuses the render instead of the
/// work-tree file (a possibly stale policy) answering. `Ok(None)`: this
/// install is the repo's owner (its policy is its own database row, which
/// `effective_share_specs` reads anyway), or no structure was found anywhere
/// (the legacy default). Reads the remote-tracking refs the last fetch left
/// (the button does not fetch); a refused or failed discovery is `Err` — the
/// render fails closed, it never guesses.
pub fn render_structure_of(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
) -> Result<Option<ProjectStructure>, String> {
    let state = db.get_shared_state(repo.id).map_err(|e| e.to_string())?;
    if state.shared_mode || state.shared_role.as_deref() == Some("main") {
        return Ok(None);
    }
    let (Some(path), Some(gh)) = (repo.local_path.as_deref(), repo.github_name.as_deref()) else {
        return Ok(None);
    };
    let root = Path::new(path);
    if !is_git_repo(root) {
        return Ok(None);
    }
    let pinned = ss::read_shared_import(db, repo.id).pinned_dev_branch;
    match ss::discover_structure(
        git,
        root,
        gh,
        pinned.as_deref(),
        &ss::AdminVerified::load(db),
    ) {
        Ok(DiscoverOutcome::Found(s, _)) => Ok(Some(s)),
        Ok(DiscoverOutcome::NotFound) => Ok(None),
        Ok(DiscoverOutcome::Untrusted(reason)) | Err(reason) => Err(reason),
    }
}

/// Whether this install's shared policy for `repo` is its OWN database row —
/// the owner side (`shared_mode` on, or the cached `main` role). The only
/// case a policy may resolve without git: a helper's policy lives in the
/// owner's published structure and must be discovered, never guessed.
pub fn policy_is_local(db: &AppDb, repo: &Repository) -> bool {
    db.get_shared_state(repo.id)
        .map(|s| s.shared_mode || s.shared_role.as_deref() == Some("main"))
        .unwrap_or(false)
}

/// `render_structure_of` with an OPTIONAL git binary. Without git no
/// authoritative discovery is possible: the owner's policy needs none
/// (`Ok(None)` — its database row answers), while a HELPER's render is
/// REFUSED (`Err`) — unavailable discovery is not evidence of absence, and
/// the work-tree copy may carry a stale ON the fetched ref has replaced.
pub fn render_structure_opt(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo: &Repository,
) -> Result<Option<ProjectStructure>, String> {
    match git {
        Some(git) => render_structure_of(db, git, repo),
        None => {
            if policy_is_local(db, repo) {
                Ok(None)
            } else {
                Err("the shared specs policy cannot be resolved: git is \
                     unavailable, so the owner's published structure cannot \
                     be discovered"
                    .to_string())
            }
        }
    }
}

/// `.gitignore` template lines dropped for a shared repo: the files that travel
/// through git (spec R10), plus `docs/sdh_skills/` (the owner commits them) and
/// `docs/superpowers/` (T-000243 — but ONLY while the per-repo `share_specs`
/// policy shares it; every consumer of this list applies that flag to the
/// superpowers line, see `gitignore_template_for` / `probe_paths`).
pub const SHARED_UNIGNORED_LINES: &[&str] = &[
    "docs/todo.md",
    "docs/done.md",
    "docs/bug-reports.md",
    "docs/backend-requirements/",
    "docs/client-requirements/",
    "docs/microservice-requirements/",
    "docs/server-requirements/",
    "docs/server-announcements/",
    "docs/microservice-announcements/",
    "docs/InOutBox/",
    "docs/sdh_skills/",
    "docs/superpowers/",
    // T-000247: the owner's codex mirror travels to helpers under the same
    // `share_specs` gate as the specs folder.
    "docs/codex/",
];

/// T-000243: the specs folder of the shared set, as the `.gitignore` line
/// spells it.
const SPECS_IGNORE_LINE: &str = "docs/superpowers/";

/// T-000247: the codex mirror root, as the `.gitignore` line spells it —
/// gated on `share_specs` exactly like the specs folder.
const CODEX_IGNORE_LINE: &str = "docs/codex/";

/// `.gitattributes` lines added for a shared repo.
pub const SHARED_ATTRIBUTE_LINES: &[&str] = &[
    "docs/todo.md merge=sdh",
    "docs/done.md merge=sdh",
    "docs/bug-reports.md merge=sdh",
    // T-000265: edit-clock ledgers merge by CRDT union per key, never
    // positionally — the driver is commutative by construction.
    ".sdh/edit-clocks/*.json merge=sdhclocks",
    ".sdh/edit-clocks/v2/**/*.json merge=sdhclocks",
    ".sdh/edit-clocks/v3/*.json merge=sdhclocks",
];

/// The `.gitignore` template to render for a repo: unchanged when it is not
/// shared, minus the shared paths when it is. Identical for every role.
/// T-000243: `docs/superpowers/` leaves the render only while the effective
/// `share_specs` policy shares it; opted out, the managed render MUST keep the
/// folder ignored even when the custom (or empty) template lacks the line —
/// off is "never committed", whatever the template says.
pub fn gitignore_template_for(template: &str, shared: bool, share_specs: bool) -> String {
    if !shared {
        return template.to_string();
    }
    let mut out: Vec<&str> = template
        .lines()
        .filter(|l| !SHARED_UNIGNORED_LINES.contains(&l.trim()))
        .collect();
    // A trailing newline is not part of any managed rule; keep the text tidy.
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    // T-000247: opted out, BOTH gated folders stay ignored even when the
    // custom (or empty) template lacks their lines — off is "never
    // committed", whatever the template says.
    if !share_specs {
        for line in [SPECS_IGNORE_LINE, CODEX_IGNORE_LINE] {
            if !out.iter().any(|l| l.trim() == line) {
                out.push(line);
            }
        }
    }
    out.join("\n")
}

/// The `.gitattributes` template to render: unchanged when not shared, plus the
/// `merge=sdh` lines when shared.
pub fn gitattributes_template_for(template: &str, shared: bool) -> String {
    if !shared || template.trim().is_empty() {
        return template.to_string();
    }
    let mut out = template.trim_end().to_string();
    out.push_str("\n\n# Shared project files merge by id (Solo Dev Hub)\n");
    out.push_str(&SHARED_ATTRIBUTE_LINES.join("\n"));
    out
}

// ---------------------------------------------------------------------------
// Pathspecs
// ---------------------------------------------------------------------------

pub(super) const SKILLS_DIR: &str = "docs/sdh_skills";
/// T-000243: the specs folder of the shared set, as a pathspec spells it.
const SPECS_DIR: &str = "docs/superpowers";
/// T-000247: the codex mirror root, as a pathspec spells it.
const CODEX_DIR: &str = "docs/codex";
const SKILLS_EXCLUDES: [&str; 2] = [
    ":(exclude)docs/sdh_skills/*.approved",
    ":(exclude)docs/sdh_skills/*.conflict",
];

fn request_rel_path(login: &str) -> String {
    format!("{}/{}.json", REQUESTS_REL_DIR, login)
}

/// T-000190 (versions): `.sdh/app-versions/<login>.json` — the last app
/// version each install published on the shared dev branch. Permanent ops
/// visibility, not a transition gate: an old binary simply has no file.
pub const APP_VERSIONS_REL_DIR: &str = ".sdh/app-versions";

/// Cap for one version file — the contract is a single short JSON object.
const MAX_APP_VERSION_BYTES: u64 = 4 * 1024;

/// `<login>.json` under the versions dir; the file name is the lower-cased
/// login (the same key the participant map uses, ASCII case-insensitive).
fn app_version_rel_path(login: &str) -> String {
    format!(
        "{}/{}.json",
        APP_VERSIONS_REL_DIR,
        login.to_ascii_lowercase()
    )
}

/// Files and folders a role commits (positive pathspecs only; see
/// `exclude_specs` for the exclusions). T-000243: `docs/superpowers/` travels
/// for BOTH the owner and a contributor — but only while `share_specs` is on;
/// a pending helper never sends specs, whatever the flag says. `docs/sdh_skills/`
/// stays main-only.
pub fn shared_pathspec(role: Role, login: &str, share_specs: bool) -> Vec<String> {
    // T-000190: every role publishes its own `.sdh/app-versions/<login>.json`.
    // An empty/invalid login (preflight callers) must not produce the literal
    // `.sdh/app-versions/.json` path — the file is skipped, never guessed.
    let own_version = ss::is_valid_request_login(login).then(|| app_version_rel_path(login));
    if role == Role::Pending {
        return [Some(request_rel_path(login)), own_version]
            .into_iter()
            .flatten()
            .collect();
    }
    let mut v: Vec<String> = CROSS_REPO_DIRS
        .iter()
        .chain(MANAGED_ROOT_FILES.iter())
        .map(|s| s.to_string())
        .collect();
    v.extend(
        [
            "docs/todo.md",
            "docs/done.md",
            "docs/bug-reports.md",
            // T-000273: the notes artifact rides the shared transport as a
            // whole-file clocked artifact (file-level UTC-LWW, spec D3) —
            // unlike the three entity-keyed task files above it.
            "docs/todo-notes.md",
        ]
        .map(String::from),
    );
    // T-000265/274: the edit-clock ledgers travel with the shared files they
    // describe — every publishing role carries them (a pending helper stays
    // in its join-request zone). They merge by CRDT union, never positionally.
    v.push(crate::sync::edit_clocks::CLOCKS_DIR.to_string());
    if role == Role::Main {
        v.push(STRUCTURE_REL_PATH.to_string());
        v.push(PROTOCOL_PATH.to_string());
        v.push(REQUESTS_REL_DIR.to_string());
        v.push(SKILLS_DIR.to_string());
    }
    if share_specs {
        v.push(SPECS_DIR.to_string());
        // T-000247: only the owner publishes its codex mirror — a helper
        // receives it through merge/ff and never commits it.
        if role == Role::Main {
            v.push(CODEX_DIR.to_string());
        }
    }
    if let Some(p) = own_version {
        v.push(p);
    }
    v
}

/// T-000241: the allow-list of paths OUR OWN commits may touch — the generic
/// shared pathspec plus the two proposal catalogs. The catalogs themselves
/// stay OUT of `shared_pathspec`: they have their own transport
/// (`sync_rule_proposals`), their own subjects and their own writers, and
/// the generic merge would not know what to do with them anyway.
fn sdh_commit_paths(role: Role, login: &str, share_specs: bool) -> Vec<String> {
    let mut v = shared_pathspec(role, login, share_specs);
    v.push(crate::sync::rule_proposals::RULE_PROPOSALS_REL_DIR.to_string());
    v.push(crate::sync::rule_proposals::RULE_DECISIONS_REL_DIR.to_string());
    // T-000190: this allow-list judges the commits WE made — it must cover
    // every install's version file, not only this login's: a pending helper's
    // plumb commit carries `.sdh/app-versions/<its login>.json` next to the
    // join request, and a file outside the list marks the branch "not ours".
    v.push(APP_VERSIONS_REL_DIR.to_string());
    v
}

fn exclude_specs(pathspec: &[String]) -> Vec<String> {
    if pathspec.iter().any(|p| p == SKILLS_DIR) {
        SKILLS_EXCLUDES.iter().map(|s| s.to_string()).collect()
    } else {
        Vec::new()
    }
}

/// Repo files that never travel: rule hand-back markers.
fn is_excluded_file(path: &str) -> bool {
    path.starts_with("docs/sdh_skills/")
        && (path.ends_with(".approved") || path.ends_with(".conflict"))
}

/// Announcement markers travel in Git, but their authority is the reader
/// and body revision, not the timestamp of an empty file. A PACT `.ack.md`
/// is a document, not a marker. Paths here are Git's slash-separated names.
fn uses_whole_file_clock(path: &str) -> bool {
    let marker = path
        .strip_prefix("docs/InOutBox/")
        .and_then(|p| {
            p.strip_prefix("inbox/")
                .or_else(|| p.strip_prefix("outbox/"))
        })
        .and_then(|p| p.split_once('/'))
        .and_then(|(_, entry)| entry.split_once('/'))
        .is_some_and(|(dir, _)| dir.ends_with(".ack"));
    !marker
        && !path.starts_with(".sdh/")
        && !is_excluded_file(path)
        && kind_for_path(path).is_none()
}

fn legacy_clock_owners<'a>(
    artifacts: impl IntoIterator<Item = &'a String>,
) -> BTreeMap<String, BTreeSet<String>> {
    use crate::sync::edit_clocks::ledger_path;
    let mut owners = BTreeMap::<_, BTreeSet<_>>::new();
    for path in artifacts {
        if kind_for_path(path).is_some() || uses_whole_file_clock(path) {
            owners
                .entry(ledger_path(path))
                .or_default()
                .insert(path.clone());
        }
    }
    owners
}

fn report_legacy_collision(out: &mut Vec<String>, clock: &str, owners: &BTreeSet<String>) {
    out.push(format!(
        "{clock}: legacy clock name collision between {}; content and ledgers held",
        owners
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    ));
}

// ---------------------------------------------------------------------------
// Small git helpers
// ---------------------------------------------------------------------------

pub(super) fn git_bytes(
    git: &GitBinary,
    root: &Path,
    args: &[&str],
    paths: &[String],
) -> Result<Vec<u8>, String> {
    let out = spawn_cmd(&git.0)
        .args(args)
        .arg("--")
        .args(paths)
        .current_dir(root)
        .output()
        .map_err(|e| format!("git {} failed to start: {}", args.first().unwrap_or(&""), e))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Listing exact paths and directories is a union, so a large selection can
/// be split without changing its meaning or hitting Windows' command limit.
fn ls_tree_entries(
    git: &GitBinary,
    root: &Path,
    rev: &str,
    paths: &[String],
) -> Result<Vec<u8>, String> {
    const MAX_ARGS: usize = 24_000;
    let args = ["ls-tree", "-r", "-z", rev];
    if paths.iter().any(|path| path.starts_with(':')) {
        // Do not separate non-literal pathspecs from the ones they qualify.
        return git_bytes(git, root, &args, paths);
    }
    let mut out = Vec::new();
    let mut start = 0;
    let mut size = 0;
    for (i, path) in paths.iter().enumerate() {
        let cost = 2 * path.encode_utf16().count() + 3;
        if size + cost > MAX_ARGS && start < i {
            out.extend(git_bytes(git, root, &args, &paths[start..i])?);
            start = i;
            size = 0;
        }
        size += cost;
    }
    out.extend(git_bytes(git, root, &args, &paths[start..])?);
    Ok(out)
}

/// `path -> blob sha` of every blob under `paths` at `rev`.
pub(super) fn ls_tree(
    git: &GitBinary,
    root: &Path,
    rev: &str,
    paths: &[String],
) -> Result<BTreeMap<String, String>, String> {
    if paths.is_empty() {
        return Ok(BTreeMap::new());
    }
    let out = ls_tree_entries(git, root, rev, paths)?;
    let mut map = BTreeMap::new();
    for rec in split_nul(&out) {
        // `<mode> SP <type> SP <sha> TAB <path>`
        let Some((meta, path)) = rec.split_once('\t') else {
            continue;
        };
        let mut it = meta.split(' ');
        let (_mode, kind, sha) = (it.next(), it.next(), it.next());
        if kind == Some("blob") {
            if let Some(sha) = sha {
                map.insert(path.to_string(), sha.to_string());
            }
        }
    }
    Ok(map)
}

/// `path -> (mode, blob sha)` under `paths` at `rev` — the mode-aware
/// variant the proposal catalogs use: a symlinked artifact is never
/// opened (`T-000241` spec, mode != symlink).
fn ls_tree_with_modes(
    git: &GitBinary,
    root: &Path,
    rev: &str,
    paths: &[String],
) -> Result<BTreeMap<String, (String, String)>, String> {
    if paths.is_empty() {
        return Ok(BTreeMap::new());
    }
    let out = ls_tree_entries(git, root, rev, paths)?;
    let mut map = BTreeMap::new();
    for rec in split_nul(&out) {
        let Some((meta, path)) = rec.split_once('\t') else {
            continue;
        };
        let mut it = meta.split(' ');
        let (mode, kind, sha) = (it.next(), it.next(), it.next());
        if kind == Some("blob") {
            if let (Some(m), Some(s)) = (mode, sha) {
                map.insert(path.to_string(), (m.to_string(), s.to_string()));
            }
        }
    }
    Ok(map)
}

/// Tracked and untracked-but-not-ignored files under `paths` in the work tree
/// (a tracked file deleted from disk is still listed).
fn ls_files(git: &GitBinary, root: &Path, paths: &[String]) -> Result<Vec<String>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let out = git_bytes(
        git,
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        paths,
    )?;
    Ok(split_nul(&out))
}

/// The subset of `pathspec` that has at least one file (tracked, or untracked
/// and not ignored). Pathspecs with nothing behind them would make `git add` /
/// `git commit` fail, so they are dropped before committing.
fn active_paths(git: &GitBinary, root: &Path, pathspec: &[String]) -> Result<Vec<String>, String> {
    let files = ls_files(git, root, pathspec)?;
    Ok(pathspec
        .iter()
        .filter(|p| {
            files
                .iter()
                .any(|f| f == *p || f.starts_with(&format!("{}/", p)))
        })
        .cloned()
        .collect())
}

/// Shared files modified in the work tree as `(path, untracked)` pairs —
/// staged, unstaged and untracked all count.
fn shared_dirty_paths(
    git: &GitBinary,
    root: &Path,
    pathspec: &[String],
) -> Result<Vec<(String, bool)>, String> {
    let mut specs = pathspec.to_vec();
    specs.extend(exclude_specs(pathspec));
    // `--untracked-files=all`: a brand-new subdirectory (a new repo's inbox,
    // a first REQ pair) must list its files individually — the default
    // collapse into one `<dir>/` entry hides them from the whole-file clock
    // stamping (T-000273) and from the exact-path dirt comparisons.
    let out = git_bytes(
        git,
        root,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
        &specs,
    )?;
    let mut res = Vec::new();
    let mut it = out.split(|b| *b == 0).filter(|s| !s.is_empty());
    while let Some(e) = it.next() {
        if e.len() < 4 {
            continue;
        }
        // A rename's old path needs a tombstone even though Git lists it
        // only as the second NUL-separated name.
        let renamed = e[0] == b'R' || e[0] == b'C';
        let untracked = e[0] == b'?' && e[1] == b'?';
        res.push((String::from_utf8_lossy(&e[3..]).into_owned(), untracked));
        if renamed {
            if let Some(old) = it.next().filter(|_| e[0] == b'R') {
                res.push((String::from_utf8_lossy(old).into_owned(), false));
            }
        }
    }
    Ok(res)
}

/// Are any of the shared files modified in the work tree (staged, unstaged or
/// untracked)?
fn shared_paths_dirty(git: &GitBinary, root: &Path, pathspec: &[String]) -> Result<bool, String> {
    shared_dirty_paths(git, root, pathspec).map(|v| !v.is_empty())
}

/// The dirt gate before a merge into the checked-out branch. A publish
/// recipient defers silently (`Clean`) — phase B commits the dirt itself. A
/// merge-only target (T-000262/D11b) first reconciles the one kind of dirt
/// that is ours to touch: `.sdh/app-versions/<login>.json` residue —
/// app-owned last-writer-wins metadata the remote may also write (the file
/// name is keyed by LOGIN, and a second install under the same login can
/// publish it). Tracked residue is reset to HEAD, untracked deleted, so the
/// incoming change installs cleanly; any other shared dirt defers as
/// `Deferred` — a merge-only install has no phase-B path that resolves it.
fn merge_deferred(
    git: &GitBinary,
    root: &Path,
    remote: &str,
    login: &str,
    pathspec: &[String],
    merge_only: bool,
    residue: Option<&activation_retry::Residue>,
) -> Result<Option<FfResult>, String> {
    if merge_only && reconcile_own_version_dirt(git, root, remote, login, pathspec)? {
        return Ok(None);
    }
    let dirty = shared_dirty_paths(git, root, pathspec)?;
    if dirty.iter().any(|(path, untracked)| {
        !*untracked || !residue.is_some_and(|r| r.paths().any(|p| p == path))
    }) {
        return Ok(Some(if merge_only {
            FfResult::Deferred {
                reason: Some(
                    "shared files are modified — commit or stash them to receive the merge".into(),
                ),
            }
        } else {
            // A publish recipient's dirt is phase B's job — deferred but
            // reported as nothing.
            FfResult::Deferred { reason: None }
        }));
    }
    Ok(None)
}

/// Is the only dirty shared path this install's own app-version file? When it
/// is and the incoming tree changes that path, restore a mergeable base at the
/// git level (checkout from HEAD / drop the untracked residue). `false` means
/// foreign dirt is present — the caller defers.
fn reconcile_own_version_dirt(
    git: &GitBinary,
    root: &Path,
    remote: &str,
    login: &str,
    pathspec: &[String],
) -> Result<bool, String> {
    let dirty = shared_dirty_paths(git, root, pathspec)?;
    if dirty.is_empty() {
        return Ok(true);
    }
    let rel = app_version_rel_path(login);
    if dirty.iter().any(|(p, _)| *p != rel) {
        return Ok(false);
    }
    let head_sha = git_sync::blob_sha_at(git, root, "HEAD", &rel)?;
    let remote_sha = git_sync::blob_sha_at(git, root, remote, &rel)?;
    if head_sha == remote_sha {
        // The merge does not touch the file — the residue is ignorable.
        return Ok(true);
    }
    for (p, untracked) in &dirty {
        if *untracked {
            std::fs::remove_file(root.join(p)).map_err(|e| format!("{}: {}", p, e))?;
        } else if head_sha.is_some() {
            // Tracked, present at HEAD → restore index + worktree.
            git_bytes(git, root, &["checkout", "HEAD"], &[p.clone()])?;
        } else {
            // Staged-added or deleted at HEAD → drop it entirely.
            git_bytes(git, root, &["rm", "-q", "-f"], &[p.clone()])?;
        }
    }
    Ok(true)
}

fn cat_blob(git: &GitBinary, root: &Path, sha: &str) -> Result<Vec<u8>, String> {
    let out = spawn_cmd(&git.0)
        .args(["cat-file", "blob", sha])
        .current_dir(root)
        .output()
        .map_err(|e| format!("git cat-file failed to start: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "git cat-file failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// Run git with `input` on stdin. The input is written from a thread: git
/// answers as it reads, so a long list could otherwise fill the output pipe
/// while we are still writing.
fn run_with_stdin(
    git: &GitBinary,
    root: &Path,
    args: &[&str],
    input: Vec<u8>,
) -> Result<std::process::Output, String> {
    let mut child = spawn_cmd(&git.0)
        .args(args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git {} failed to start: {}", args.first().unwrap_or(&""), e))?;
    let mut stdin = child.stdin.take().ok_or("no stdin for git")?;
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child
        .wait_with_output()
        .map_err(|e| format!("git {} failed: {}", args.first().unwrap_or(&""), e))?;
    let _ = writer.join();
    Ok(out)
}

/// Blob sha each existing regular file would get from `git add` (clean / eol
/// filters applied), in one `git hash-object --stdin-paths` call.
fn hash_files(
    git: &GitBinary,
    root: &Path,
    files: &[String],
) -> Result<HashMap<String, String>, String> {
    if files.is_empty() {
        return Ok(HashMap::new());
    }
    let input = (files.join(
        "
",
    ) + "
")
    .into_bytes();
    let out = run_with_stdin(git, root, &["hash-object", "--stdin-paths"], input)?;
    if !out.status.success() {
        return Err(format!(
            "git hash-object failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let shas: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .collect();
    if shas.len() != files.len() {
        return Err("git hash-object returned an unexpected number of lines".into());
    }
    Ok(files.iter().cloned().zip(shas).collect())
}

/// CRLF -> LF for valid UTF-8 text (an autocrlf checkout must not look changed).
pub(super) fn normalize(bytes: Vec<u8>) -> Vec<u8> {
    match String::from_utf8(bytes) {
        Ok(s) if s.contains("\r\n") => s.replace("\r\n", "\n").into_bytes(),
        Ok(s) => s.into_bytes(),
        Err(e) => e.into_bytes(),
    }
}

fn read_worktree(root: &Path, rel: &str) -> Option<Vec<u8>> {
    let p = root.join(rel);
    let meta = std::fs::symlink_metadata(&p).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    std::fs::read(&p).ok()
}

/// The deterministic authoring marker of one stamping event (spec: `src`
/// cannot be the commit sha — the ledger rides INSIDE the commit it would
/// name). Derived from the branch parent and the file, so a re-run of the
/// same event reproduces the same marker and no transport copy can ever
/// collide with it.
fn stamp_src_marker(head_sha: &str, rel: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(head_sha.as_bytes());
    h.update(b":");
    h.update(rel.as_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{:02x}", b)).collect();
    format!("w:{}", &hex[..16])
}

/// Publish pending epoch-bound edits directly on the fetched parent. The
/// value and UTC stay the same; only the proved writer binding changes.
/// Called only after the planner verifies both snapshots.
fn rebind_parked_primaries(
    git: &GitBinary,
    root: &Path,
    remote: &str,
    marker: &str,
    recovered: bool,
    login: &str,
    parked: &ParkedJoin,
    proof_heads: &[String],
    changes: &mut [FileChange],
) -> Result<(), String> {
    use crate::sync::edit_clocks::{ClockEntry, ClockLedger, CLOCKS_DIR};
    // An introduction already reachable on another enrolled head is
    // published proof. Retain its binding rather than introducing it again.
    let other_proofs = proof_heads.iter().filter(|tip| tip.as_str() != remote);
    let pending = if !parked.primaries.is_empty() && other_proofs.clone().next().is_some() {
        let revs = parked
            .primaries
            .iter()
            .map(|primary| primary.tip.clone())
            .chain(other_proofs.map(|tip| format!("^{tip}")))
            .chain(std::iter::once(format!("^{remote}")))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let out = run_with_stdin(
            git,
            root,
            &["--no-replace-objects", "rev-list", "--stdin"],
            revs.into_bytes(),
        )?;
        if !out.status.success() {
            return Err(format!(
                "cannot verify unpublished edit ancestry: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Some(
            std::str::from_utf8(&out.stdout)
                .map_err(|e| e.to_string())?
                .lines()
                .map(str::to_owned)
                .collect::<HashSet<_>>(),
        )
    } else {
        None
    };
    let mut verified_parents = HashMap::new();
    let read = |rev: &str, path: &str| git_sync::show_file(git, root, rev, path);
    let clock_prefix = format!("{CLOCKS_DIR}/");
    let writer_prefix = if recovered { "w2:" } else { "w:" };
    for i in 0..changes.len() {
        let Some(clock) = changes[i].rel_path.to_str() else {
            continue;
        };
        if !clock.starts_with(&clock_prefix) {
            continue;
        }
        let Some(FileContent::Bytes(bytes)) = &changes[i].content else {
            continue;
        };
        let mut planned = ClockLedger::parse_at(bytes, clock)?;
        let path = planned.file.clone();
        let existing = committed_ledger(git, root, remote, &path, false)?;
        // A retry or later merge can still hold the primary's old binding.
        // The destination already proves the same decision in its own
        // history. Do not replace that binding in a journal-only publish.
        if let Some(existing) = &existing {
            for (key, entry) in &mut planned.entries {
                if let Some(old) = existing.get(key).filter(|old| {
                    old.src.starts_with(writer_prefix)
                        && entry.src.starts_with(writer_prefix)
                        && old.same_decision(entry)
                }) {
                    entry.clone_from(old);
                }
            }
        }
        let doc = changes
            .iter()
            .find(|change| change.rel_path == Path::new(&path));
        if let Some(doc) = doc.filter(|_| {
            planned
                .entries
                .values()
                .any(|e| e.src.starts_with(writer_prefix))
                && parked.primaries.iter().any(|p| p.paths.contains(&path))
        }) {
            let content = match &doc.content {
                Some(FileContent::Bytes(bytes)) => Some(bytes.clone()),
                Some(FileContent::Blob { sha, .. }) => Some(cat_blob(git, root, sha)?),
                None => None,
            };
            let delta = |before: Option<Vec<u8>>, after: Option<&[u8]>| {
                crate::sync::clock_stamp::committed_edit_delta(
                    &path,
                    before.as_deref(),
                    after,
                    (b"", b""),
                    0,
                )
            };
            let delivery = delta(read(remote, &path)?, content.as_deref())?;
            let binding = |rev: &str| {
                let mut src = stamp_src_marker(rev, &path);
                if recovered {
                    src.insert(1, '2');
                }
                src
            };
            let to_parent = binding(remote);
            let binds = |delta: &ClockLedger, key: &str, entry: &ClockEntry| {
                delta
                    .get(key)
                    .is_some_and(|e| e.h == entry.h && e.del == entry.del)
            };
            // Both deltas must prove the exact same value. A transport
            // delta carrying a stamp from an ancestor cannot mint evidence.
            for candidate in parked.primaries.iter().rev().filter(|candidate| {
                ss::logins_equal(&candidate.participant, login)
                    && candidate.paths.contains(&path)
                    && pending
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&candidate.tip))
            }) {
                let parent = candidate.parent.as_str();
                let from_parent = binding(parent);
                let eligible = |key: &str, entry: &ClockEntry| {
                    from_parent != to_parent
                        && entry.src == from_parent
                        && existing.as_ref().and_then(|l| l.get(key)) != Some(entry)
                        && binds(&delivery, key, entry)
                };
                if !planned
                    .entries
                    .iter()
                    .any(|(key, entry)| eligible(key, entry))
                {
                    continue;
                }
                let verified = match verified_parents.entry(parent) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        *entry.insert(protocol_blob(git, root, parent)?.as_deref() == Some(marker))
                    }
                };
                if !verified {
                    continue;
                }
                let introduced = candidate.introductions(git, root, &path, &from_parent)?;
                for (key, entry) in &mut planned.entries {
                    if eligible(key, entry) && introduced.get(key) == Some(entry) {
                        entry.src.clone_from(&to_parent);
                    }
                }
            }
        }
        changes[i].content = Some(FileContent::Bytes(planned.serialize()?.into_bytes()));
    }
    Ok(())
}

/// T-000274: the write side of the UTC chronology at the primary commit
/// path. Before the current branch's auto-commit, diff each shared task
/// file's work-tree content against HEAD and stamp exactly what changed —
/// the ledger files then ride the SAME commit as the content they describe
/// (the atomic content+clocks rule). Transport/merge results produce no
/// diff here (their bytes arrived through refs, not the work tree delta) and
/// therefore never restamp. A corrupt ledger freezes its file for the pass
/// — never silently rewritten, never dropped (the diagnostics slice of
/// T-000266 surfaces the freeze as a sync issue).
#[cfg(test)]
fn stamp_worktree(
    git: &GitBinary,
    root: &Path,
    pathspec: &[String],
    diagnostics: &mut Vec<String>,
) -> Result<BTreeSet<String>, String> {
    stamp_worktree_with_layout(
        git,
        root,
        pathspec,
        false,
        None,
        BTreeSet::new(),
        &super::local_req_closure::DeletionFences::default(),
        diagnostics,
    )
}

fn stamp_worktree_with_layout(
    git: &GitBinary,
    root: &Path,
    pathspec: &[String],
    migrate: bool,
    recovered_marker: Option<&str>,
    mut held: BTreeSet<String>,
    req_fences: &super::local_req_closure::DeletionFences,
    diagnostics: &mut Vec<String>,
) -> Result<BTreeSet<String>, String> {
    use crate::sync::edit_clocks::{
        compact_ledger_path, encoded_ledger_path, ledger_path, read_compact, read_pair,
        read_worktree_file, ClockLedger, CLOCKS_DIR, COMPACT_FORMAT_VERSION, MAX_BYTES,
    };
    let reserved = held.clone();
    let mut req_paths = BTreeSet::new();
    for path in req_fences.paths() {
        for bound in
            std::iter::once(path.clone()).chain(super::local_req_closure::body_for_copy(path))
        {
            req_paths.extend(edit_clocks::ledger_locations(&bound));
            req_paths.insert(bound);
        }
    }
    let req_paths: Vec<_> = req_paths.into_iter().collect();
    let staged = super::local_req_closure::staged(git, root, &req_paths)?;
    let staged_change = |p: &str| {
        staged.contains(p) || edit_clocks::ledger_locations(p).any(|l| staged.contains(&l))
    };
    for path in req_fences.paths() {
        let locations: Vec<_> = crate::sync::edit_clocks::ledger_locations(path).collect();
        if staged_change(path)
            || super::local_req_closure::body_for_copy(path)
                .as_deref()
                .is_some_and(staged_change)
        {
            diagnostics.push(format!("{path}: preserve staged REQ content and clocks"));
            held.insert(path.clone());
            held.extend(locations);
        }
    }
    let mut dirty = shared_dirty_paths(git, root, pathspec)?;
    dirty.retain(|(path, _)| !held.contains(path));
    if dirty.is_empty() {
        return Ok(held);
    }
    let head = git_sync::rev_parse(git, root, "HEAD")?.ok_or("HEAD disappeared before stamping")?;
    let protocol = protocol_at(git, root, &head)?;
    let active = protocol.is_some();
    let compact = protocol
        .as_ref()
        .is_some_and(|(_, protocol)| protocol.compact());
    let marker = protocol.as_ref().map(|(oid, _)| oid.as_str());
    if recovered_marker.is_some() && marker != recovered_marker
        || compact && recovered_marker.is_none()
    {
        return Err(format!(
            "{PROTOCOL_PATH}: sync the enrolled branch to canonical chronology before stamping"
        ));
    }
    let prefix = format!("{CLOCKS_DIR}/");
    if !compact && !migrate && dirty.iter().any(|(p, _)| encoded_ledger_path(p).is_some()) {
        let mut artifacts: BTreeSet<_> = ls_files(git, root, pathspec)?.into_iter().collect();
        artifacts.extend(ls_tree(git, root, &head, pathspec)?.into_keys());
        for (clock, owners) in legacy_clock_owners(artifacts.iter()).into_iter() {
            if owners.len() > 1 {
                report_legacy_collision(diagnostics, &clock, &owners);
                held.extend(owners);
                held.insert(clock);
            }
        }
    }
    for (rel, _) in dirty {
        let kind = kind_for_path(&rel);
        let ledger_only = rel.starts_with(&prefix);
        if !ledger_only && kind.is_none() && !uses_whole_file_clock(&rel) {
            continue;
        }
        let encoded = if compact && !ledger_only {
            Some(compact_ledger_path(&rel)?)
        } else {
            encoded_ledger_path(&rel)
        };
        let legacy = ledger_path(&rel);
        if encoded.as_ref().is_some_and(|p| reserved.contains(p)) || reserved.contains(&legacy) {
            diagnostics.push(format!(
                "{rel}: an interrupted activation owns its worktree journal"
            ));
            held.insert(rel);
            continue;
        }
        if held.contains(&rel) || held.contains(&legacy) {
            continue;
        }
        let clock = if ledger_only {
            rel.clone()
        } else {
            encoded
                .as_ref()
                .filter(|_| migrate || compact)
                .unwrap_or(&legacy)
                .clone()
        };
        let stamp = || -> Result<(), String> {
            let wt_clock = read_worktree_file(root, &clock, Some(MAX_BYTES))?;
            let head_clock =
                git_sync::show_file_capped(git, root, &head, &clock, MAX_BYTES as u64)?;
            if ledger_only {
                for bytes in [&wt_clock, &head_clock].into_iter().flatten() {
                    if req_lanes::in_docs(&ClockLedger::parse_at(bytes, &clock)?.file) {
                        return Err("remote REQ edit clocks require paired lane publication".into());
                    }
                }
                if !migrate && clock.starts_with(&format!("{CLOCKS_DIR}/v2/")) {
                    return Err("encoded clock writes require compatible writers".into());
                }
                if let Some(bytes) = &wt_clock {
                    let new = ClockLedger::parse_at(bytes, &clock)?;
                    if (new.format == COMPACT_FORMAT_VERSION) != compact {
                        return Err("wrong chronology for journal".into());
                    }
                    if let Some(bytes) = &head_clock {
                        let old = ClockLedger::parse_at(bytes, &clock)?;
                        if old.file != new.file {
                            return Err(format!(
                                "legacy ledger owner changed from {} to {}",
                                old.file, new.file
                            ));
                        }
                        for key in old.quarantined_keys(unix_now()) {
                            if old.get(&key) != new.get(&key) {
                                return Err(format!("far-future stamp freezes {key}"));
                            }
                        }
                    }
                } else if head_clock.is_some() {
                    return Err("a tracked edit-clock ledger cannot be deleted".into());
                }
                return Ok(());
            }
            let old = git_sync::show_file(git, root, &head, &rel)?;
            let new = read_worktree_file(root, &rel, None)?;
            // A whole-file stamp is compared with the committed blob during replay.
            // Git can clean mixed line endings even on the first add of a document.
            let new = match new {
                Some(bytes) if kind.is_none() => {
                    let oid = git_sync::hash_object_write(git, root, &rel, &bytes)?;
                    Some(cat_blob(git, root, &oid)?)
                }
                other => other,
            };
            let new_present = new.is_some();
            let use_encoded = encoded.as_deref().filter(|_| migrate);
            if let Some(path) = encoded.as_deref().filter(|_| !compact && !migrate) {
                if read_worktree_file(root, path, Some(MAX_BYTES))?.is_some()
                    || git_sync::show_file_capped(git, root, &head, path, MAX_BYTES as u64)?
                        .is_some()
                {
                    return Err("encoded clock writes require compatible writers".into());
                }
            }
            let read = |path: &str| {
                if path == clock {
                    head_clock
                        .as_deref()
                        .map(|b| ClockLedger::parse_at(b, path))
                        .transpose()
                } else {
                    git_sync::show_file_capped(git, root, &head, path, MAX_BYTES as u64)?
                        .map(|b| ClockLedger::parse_at(&b, path))
                        .transpose()
                }
            };
            let parent = if compact {
                read_compact(&rel, read)
            } else {
                read_pair(&rel, use_encoded, read)
            }?;
            if active && parent.is_none() && old.is_some() {
                return Err(format!("missing edit clocks on HEAD for {rel}"));
            }
            let read = |path: &str| {
                if path == clock {
                    wt_clock
                        .as_deref()
                        .map(|b| ClockLedger::parse_at(b, path))
                        .transpose()
                } else {
                    read_worktree_file(root, path, Some(MAX_BYTES))?
                        .map(|b| ClockLedger::parse_at(&b, path))
                        .transpose()
                }
            };
            let mut ledger = match if compact {
                read_compact(&rel, read)
            } else {
                read_pair(&rel, use_encoded, read)
            }? {
                Some(ledger) if head_clock.is_some() && wt_clock.is_none() => {
                    return Err(format!(
                        "a tracked edit-clock ledger for {} cannot be deleted",
                        ledger.file
                    ));
                }
                Some(ledger) => ledger,
                None if parent.is_some() => {
                    return Err("a tracked edit-clock ledger cannot be deleted".into())
                }
                None => ClockLedger::new(&rel),
            };
            if compact {
                ledger.format = COMPACT_FORMAT_VERSION;
            }
            let mut src = stamp_src_marker(&head, &rel);
            if recovered_marker.is_some() {
                src.insert(1, '2');
            }
            let now = unix_now();
            if let Some(parent) = &parent {
                for key in parent.quarantined_keys(now) {
                    if parent.get(&key) != ledger.get(&key) {
                        return Err(format!("far-future stamp freezes {key}"));
                    }
                }
            }
            crate::sync::clock_stamp::check_frozen(
                kind,
                old.as_deref(),
                new.as_deref(),
                &ledger,
                now,
            )?;
            let mut edits = ClockLedger::new(&rel);
            if let Some(kind) = kind {
                let old = normalize(old.unwrap_or_default());
                let new = normalize(new.unwrap_or_default());
                let old = std::str::from_utf8(&old).map_err(|e| format!("{rel}: {e}"))?;
                let new = std::str::from_utf8(&new).map_err(|e| format!("{rel}: {e}"))?;
                crate::sync::clock_stamp::stamp_file_delta(kind, old, new, &mut edits, now, &src);
            } else {
                let edit_time = if new.is_none() && old.is_some() && req_fences.contains(&rel) {
                    let prior = parent.as_ref().and_then(|l| l.get(edit_clocks::FILE_KEY));
                    let body = super::local_req_closure::body_for_copy(&rel)
                        .ok_or("invalid pending REQ path")?;
                    let body_ledger = if body == rel {
                        None
                    } else {
                        pinned_mirror_file(git, root, &head, &body)?.1
                    };
                    let body_clock = if body == rel {
                        prior
                    } else {
                        body_ledger
                            .as_ref()
                            .and_then(|l| l.get(edit_clocks::FILE_KEY))
                    };
                    req_fences.for_path(&rel, prior, body_clock)?.unwrap_or(now)
                } else {
                    now
                };
                crate::sync::clock_stamp::stamp_whole_file_change(
                    old.as_deref(),
                    new.as_deref(),
                    &mut edits,
                    edit_time,
                    &src,
                );
            }
            let changed = crate::sync::clock_stamp::apply_worktree_edits(
                &mut ledger,
                parent.as_ref(),
                edits,
                now,
            )?;
            if changed
                || (active && parent.is_none() && new_present)
                || (use_encoded.is_some() && wt_clock.is_none() && parent.is_some())
            {
                let dest = root.join(&clock);
                let dir = dest.parent().ok_or("edit-clock directory missing")?;
                let bytes = ledger.serialize()?;
                use std::io::Write;
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
                tmp.write_all(bytes.as_bytes()).map_err(|e| e.to_string())?;
                tmp.persist(dest).map_err(|e| e.to_string())?;
            }
            Ok(())
        };
        if let Err(e) = stamp() {
            diagnostics.push(format!("{clock}: {e}; content and ledger held"));
            held.insert(rel);
            held.insert(clock);
            held.insert(legacy);
            held.extend(encoded);
        }
    }
    Ok(held)
}

#[cfg(test)]
fn stamp_worktree_clocks(git: &GitBinary, root: &Path) {
    stamp_worktree(git, root, &IMPORT_FILES.map(str::to_owned), &mut vec![]).unwrap();
}

#[cfg(test)]
fn stamp_whole_file_clocks(git: &GitBinary, root: &Path, pathspec: &[String]) {
    stamp_worktree(git, root, pathspec, &mut vec![]).unwrap();
}

fn same_branch(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn local_ref(branch: &str) -> String {
    format!("refs/heads/{}", branch)
}

fn remote_ref(branch: &str) -> String {
    format!("refs/remotes/{}/{}", REMOTE, branch)
}

// ---------------------------------------------------------------------------
// Plumbing: commit the shared files into a branch that is not checked out
// ---------------------------------------------------------------------------

fn commit_message(login: &str) -> (String, String) {
    (
        "chore(sdh-sync): sync shared files".to_string(),
        format!(
            "Shared project files merged and synced by Solo Dev Hub.\n\nSDH-Participant: {}",
            login
        ),
    )
}

/// The blob sha `path` had the last time `rev`'s history held it: `rev`'s own
/// copy, or the one before the commit that deleted it. `None` when `rev` never
/// had the file.
#[cfg(test)]
fn last_version_sha(git: &GitBinary, root: &Path, rev: &str, path: &str) -> Option<String> {
    if let Ok(Some(sha)) = git_sync::blob_sha_at(git, root, rev, path) {
        return Some(sha);
    }
    let out = spawn_cmd(&git.0)
        .args(["rev-list", "-1", rev, "--", path])
        .current_dir(root)
        .output()
        .ok()?;
    let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || commit.is_empty() {
        return None;
    }
    git_sync::blob_sha_at(git, root, &format!("{}^", commit), path)
        .ok()
        .flatten()
}

/// T-000274: the clock verdict for one re-add candidate after a merge —
/// `Some(adopt)` when the post-merge union ledger carries a FILE_KEY
/// winner for the artifact, `None` when there is no stamp evidence (or
/// the protocol is not active) and the caller falls back to the positional
/// touched-check. Recheck both immutable trees, not just the ledger ort
/// selected (a one-sided ledger change bypasses its driver). A tombstone means
/// the deletion stands — re-adding it would be the oscillation the REQ-018
/// archaeology documented — and a live winner adopts only when the
/// remote's content IS that winner.
fn clock_verdict_for_adopt(
    git: &GitBinary,
    root: &Path,
    merged: &str,
    remote: &str,
    path: &str,
    remote_blob: &str,
) -> Result<Option<bool>, String> {
    use crate::sync::edit_clocks::{ClockLedger, FILE_KEY};
    let mut union = ClockLedger::new(path);
    for rev in [merged, remote] {
        let required = rev == remote && protocol_blob(git, root, rev)?.is_some();
        if let Some(side) = committed_ledger(git, root, rev, path, required)? {
            union = union.merge(&side);
        }
    }
    union.serialize()?;
    union.require_unfrozen(unix_now())?;
    let Some(entry) = union.get(FILE_KEY) else {
        return Ok(None);
    };
    let remote_bytes = cat_blob(git, root, remote_blob)?;
    Ok(Some(matches!(
        file_winner(entry, None, Some(&remote_bytes)),
        FileWinner::TheirsHolds
    )))
}

/// T-000273: which side holds the content the file-level clock winner
/// describes. Tombstone — the winning entry is a deletion. `NeitherHolds`
/// means the fleet winner lives on a third machine; picking either local
/// copy would install a stale version, so the arms leave everything
/// standing until the winner propagates.
enum FileWinner {
    Tombstone,
    OursHolds,
    TheirsHolds,
    NeitherHolds,
}

fn file_winner(
    entry: &crate::sync::edit_clocks::ClockEntry,
    ours: Option<&[u8]>,
    theirs: Option<&[u8]>,
) -> FileWinner {
    use crate::sync::edit_clocks::value_hash;
    if entry.del {
        return if entry.h.is_empty() {
            FileWinner::Tombstone
        } else {
            FileWinner::NeitherHolds
        };
    }
    let oh = ours.map(value_hash);
    let th = theirs.map(value_hash);
    if oh.as_deref() == Some(entry.h.as_str()) {
        FileWinner::OursHolds
    } else if th.as_deref() == Some(entry.h.as_str()) {
        FileWinner::TheirsHolds
    } else {
        FileWinner::NeitherHolds
    }
}

/// Is `sub` a subsequence of `full` — every element found in order? The
/// (None,Some) arm reads `is_subsequence(theirs_blobs, ours_blobs)` as "the
/// branch is a pure follower of this path's history with us".
fn is_subsequence(sub: &[String], full: &[String]) -> bool {
    let mut it = full.iter();
    sub.iter().all(|s| it.any(|f| f == s))
}

/// Files only the owner writes: the owner's copy always wins.
fn sole_writer(path: &str) -> bool {
    path == STRUCTURE_REL_PATH || path == PROTOCOL_PATH || path.starts_with("docs/sdh_skills/")
}

/// `.sdh/requests/<login>.json` of a login that is a participant by now.
fn is_approved_request(path: &str, approved: &[String]) -> bool {
    path.strip_prefix(&format!("{}/", REQUESTS_REL_DIR))
        .and_then(|n| n.strip_suffix(".json"))
        .is_some_and(|stem| approved.iter().any(|l| ss::logins_equal(l, stem)))
}

/// How many commits of a path's history are looked at.
const HISTORY_CAP: usize = 200;

/// The blobs `path` had in the history of `rev`, newest first (at most
/// `HISTORY_CAP` commits, a blob once per commit that gave it to the file): one
/// `git log --raw` call.
fn blobs_in_history(git: &GitBinary, root: &Path, rev: &str, path: &str) -> Vec<String> {
    let cap = format!("-n{}", HISTORY_CAP);
    let Ok(out) = spawn_cmd(&git.0)
        .args([
            "log",
            "--raw",
            "--no-abbrev",
            "--topo-order",
            "-m",
            "--format=%H",
            cap.as_str(),
            rev,
            "--",
            path,
        ])
        .current_dir(root)
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let zero = "0".repeat(40);
    let mut blobs: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if !line.starts_with(':') {
            continue;
        }
        // :<old mode> <new mode> <old sha> <new sha> <status>
        if let Some(new) = line.split_whitespace().nth(3) {
            if new != zero {
                blobs.push(new.to_string());
            }
        }
    }
    blobs
}

/// Index of the OLDEST occurrence of every blob of a newest-first list: the
/// point where that content first appeared in the history.
fn oldest_positions(blobs: &[String]) -> HashMap<&str, usize> {
    let mut m = HashMap::new();
    for (i, b) in blobs.iter().enumerate() {
        m.insert(b.as_str(), i);
    }
    m
}

/// The last version of `path` the histories of `ours_rev` and `theirs_rev`
/// agreed on (each looked at to `HISTORY_CAP` commits). Two branches that only
/// ever exchange plumbed commits share no merge-base after the file was born,
/// but they do share its blobs; this is the base of a three-way merge between
/// them. Content recurs (a task moves out of a file and the file equals an
/// older version), so a blob is judged by where it FIRST appeared on each side,
/// not by its latest occurrence: the shared blob whose first appearances are
/// the most recent on both sides wins (smallest sum of ages, ours first on a
/// tie). `None` when they never held the same version. Production code calls
/// `blobs_in_history` + `common_of` directly (T-000226); this wrapper is kept
/// for the tests of the heuristic.
#[cfg(test)]
fn last_common_blob(
    git: &GitBinary,
    root: &Path,
    ours_rev: &str,
    theirs_rev: &str,
    path: &str,
) -> Option<String> {
    let ours = blobs_in_history(git, root, ours_rev, path);
    if ours.is_empty() {
        return None;
    }
    let theirs = blobs_in_history(git, root, theirs_rev, path);
    common_of(&ours, &theirs)
}

/// The heuristic of `last_common_blob` over two newest-first blob lists.
fn common_of(ours: &[String], theirs: &[String]) -> Option<String> {
    let (po, pt) = (oldest_positions(ours), oldest_positions(theirs));
    po.iter()
        .filter_map(|(b, i)| pt.get(b).map(|j| (i + j, *i, *b)))
        .min()
        .map(|(_, _, b)| b.to_string())
}

/// Contents of blobs in one `git cat-file --batch` call; a blob git does not
/// have is left out.
fn cat_blobs(
    git: &GitBinary,
    root: &Path,
    shas: &[&str],
) -> Result<HashMap<String, Vec<u8>>, String> {
    let specs: Vec<String> = shas.iter().map(|s| s.to_string()).collect();
    let got = cat_specs(git, root, &specs)?;
    let mut out = HashMap::new();
    for (sha, data) in shas.iter().zip(got) {
        if let Some(d) = data {
            out.insert(sha.to_string(), d);
        }
    }
    Ok(out)
}

/// Object contents of `specs` in INPUT order — one `git cat-file --batch`
/// call, `None` where git answered `missing` or resolved to a non-blob. A
/// spec may be any rev expression (`<sha>` or `<rev>:<path>`); the answers
/// keep position, which is what an ordered ancestor history needs.
fn cat_specs(
    git: &GitBinary,
    root: &Path,
    specs: &[String],
) -> Result<Vec<Option<Vec<u8>>>, String> {
    cat_specs_with_args(git, root, specs, &["cat-file", "--batch"])
}

fn cat_specs_with_args(
    git: &GitBinary,
    root: &Path,
    specs: &[String],
    args: &[&str],
) -> Result<Vec<Option<Vec<u8>>>, String> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let input = (specs.join("\n") + "\n").into_bytes();
    let out = run_with_stdin(git, root, args, input)?;
    if !out.status.success() {
        return Err(format!(
            "git cat-file failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // <sha> <type> <size>\n<content>\n, or <spec> missing\n
    let buf = out.stdout;
    let mut res: Vec<Option<Vec<u8>>> = Vec::with_capacity(specs.len());
    let mut pos = 0;
    while pos < buf.len() {
        let Some(nl) = buf[pos..].iter().position(|&c| c == b'\n') else {
            break;
        };
        let header = String::from_utf8_lossy(&buf[pos..pos + nl]).into_owned();
        pos += nl + 1;
        let mut it = header.split_whitespace();
        let _sha = it.next();
        match it.next() {
            Some("missing") => res.push(None),
            Some(kind) => {
                let Some(size) = it.next().and_then(|s| s.parse::<usize>().ok()) else {
                    break;
                };
                if pos + size > buf.len() {
                    break;
                }
                let data = buf[pos..pos + size].to_vec();
                pos += size + 1;
                res.push((kind == "blob").then_some(data));
            }
            None => break,
        }
    }
    Ok(res)
}

/// The versions of a shared file the two histories held, as the inputs of the
/// per-entity merge: the distinct normalized texts and, per side, the index of
/// each commit's version OLDEST first. A blob that is missing or not text is
/// left out of both histories; `None` only when git cannot be asked at all (the
/// caller then merges against the single whole-file base).
fn history_versions(
    git: &GitBinary,
    root: &Path,
    ours: &[String],
    theirs: &[String],
) -> Option<(Vec<String>, Vec<usize>, Vec<usize>)> {
    let mut uniq: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for b in ours.iter().chain(theirs.iter()) {
        if seen.insert(b.as_str()) {
            uniq.push(b.as_str());
        }
    }
    let blobs = cat_blobs(git, root, &uniq).ok()?;
    let mut versions: Vec<String> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    for sha in &uniq {
        // A blob that is missing or not text drops out of the histories alone.
        let Some(raw) = blobs.get(*sha) else {
            continue;
        };
        let Ok(text) = String::from_utf8(normalize(raw.clone())) else {
            continue;
        };
        index.insert(sha, versions.len());
        versions.push(text);
    }
    let seq = |list: &[String]| -> Vec<usize> {
        list.iter()
            .rev()
            .filter_map(|b| index.get(b.as_str()).copied())
            .collect()
    };
    Some((versions, seq(ours), seq(theirs)))
}

/// How many positions of the file's timeline behind the merge-base the
/// stale check looks at (T-000260/D5b).
const ANCESTOR_CAP: usize = 32;

/// The ordered ancestor history of `path` behind AND AT `merge_base`
/// (T-000260/D5b-machinery): commits that touched the path, oldest first,
/// bounded at the newest `ANCESTOR_CAP`; each position holds the file's
/// text at that commit — `None` where the file was absent (or is not text).
/// Two git calls: the log, then one `cat-file --batch` of `<commit>:<path>`
/// specs — occurrences preserved, which a dedup lookup cannot do.
pub(crate) fn ancestor_states(
    git: &GitBinary,
    root: &Path,
    merge_base: &str,
    path: &str,
) -> Vec<Option<String>> {
    let cap = format!("-n{}", ANCESTOR_CAP);
    let Ok(out) = spawn_cmd(&git.0)
        .args(["log", "--format=%H", cap.as_str(), merge_base, "--", path])
        .current_dir(root)
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut commits: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    commits.reverse();
    let specs: Vec<String> = commits.iter().map(|c| format!("{}:{}", c, path)).collect();
    let Ok(blobs) = cat_specs(git, root, &specs) else {
        return Vec::new();
    };
    blobs
        .into_iter()
        .map(|b| b.and_then(|v| String::from_utf8(normalize(v)).ok()))
        .collect()
}

/// T-000260/D5: the merge driver's provenance-aware entry — merge the
/// three `%O`/`%A`/`%B` texts of `path` with the real remote commit
/// `theirs_rev` (found through `GITHEAD_<oid>`): per-entity bases from both
/// histories plus the ancestor timeline behind the merge-base for the
/// stale check. Any failure means "no provenance" — the driver falls back
/// to the flat merge (`merge.sdh.recursive = sdhflat` keeps inner
/// recursive merges flat in the first place).
pub(crate) fn merge_shared_with_history(
    git: &GitBinary,
    root: &Path,
    path: &str,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    theirs_rev: &str,
) -> Result<String, String> {
    let kind = kind_for_path(path).ok_or_else(|| format!("not a shared file: {}", path))?;
    let text = |v: &[u8]| -> Result<String, String> {
        String::from_utf8(normalize(v.to_vec())).map_err(|e| e.to_string())
    };
    let (base, ours, theirs) = (text(base)?, text(ours)?, text(theirs)?);
    let ours_hist = blobs_in_history(git, root, "HEAD", path);
    let theirs_hist = blobs_in_history(git, root, theirs_rev, path);
    let Some((versions, os, ts)) = history_versions(git, root, &ours_hist, &theirs_hist) else {
        return Err("no shared history for the file".to_string());
    };
    let merge_base = git_sync::merge_base(git, root, "HEAD", theirs_rev)
        .ok()
        .flatten();
    let ancestors = merge_base
        .as_ref()
        .map(|mb| ancestor_states(git, root, mb, path))
        .unwrap_or_default();
    let ancestry = merge_base
        .as_ref()
        .and_then(|mb| git_sync::blob_sha_at(git, root, mb, path).ok().flatten())
        .and_then(|sha| cat_blob(git, root, &sha).ok())
        .and_then(|v| String::from_utf8(normalize(v)).ok());
    merge_shared_file_with_ancestors(
        kind,
        &base,
        ancestry.as_deref(),
        &versions,
        &os,
        &ts,
        &ancestors,
        &ours,
        &theirs,
    )
    .map_err(|e| e.to_string())
}

/// The clocked twin of `merge_shared_with_history` (T-000267/D1a): the
/// merge driver's post-activation path. Same history assembly for the
/// per-entity bases, but every tie resolves by the union ledger of HEAD and
/// the merging ref — and a missing shared history is no longer an error,
/// because stamps need no ancestry (the positional fallback the positional
/// twin degrades to is abolished post-activation). Returns the diagnostics
/// alongside: a stamp-poor resolution is loud, never silent.
pub(crate) fn merge_shared_with_history_clocked(
    git: &GitBinary,
    root: &Path,
    path: &str,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    ours_rev: &str,
    theirs_rev: &str,
) -> Result<(String, Vec<String>), String> {
    use crate::sync::edit_clocks::{ledger_path, MAX_ENTRIES, STRUCTURE_KEY};
    let kind = kind_for_path(path).ok_or_else(|| format!("not a shared file: {}", path))?;
    let clock_rel = ledger_path(path); // these three document addresses are fixed
    if let Some((marker, structure, origin)) =
        driver_recovered_origin(git, root, &[ours_rev, theirs_rev])?
    {
        for rev in [ours_rev, theirs_rev] {
            verify_recovered_input(
                git,
                root,
                rev,
                &marker,
                vec![path.into()],
                &structure,
                &origin,
            )?;
        }
    }
    let side = |rev: &str, input: &[u8]| {
        let tree = ls_tree_with_modes(git, root, rev, &[path.into()])?;
        let (mode, sha) = tree
            .get(path)
            .ok_or_else(|| format!("{rev}:{path}: input blob missing"))?;
        if !matches!(mode.as_str(), "100644" | "100755") {
            return Err(format!("{rev}:{path}: not a regular input file"));
        }
        if cat_blob(git, root, sha)? != input {
            return Err(format!(
                "{rev}:{path}: driver input differs from committed bytes"
            ));
        }
        committed_ledger(git, root, rev, path, true)?
            .ok_or_else(|| format!("{rev}:{clock_rel}: missing edit clocks for {path}"))
    };
    let left = side(ours_rev, ours)?;
    let right = side(theirs_rev, theirs)?;
    let equal_divergent = left.entries == right.entries && ours != theirs;
    let now = unix_now();
    let inconsistency = || {
        format!("{path}: divergent edits have identical journals ({clock_rel}); run SDH sync before merging")
    };
    let check_bound_delta = |input: &[u8]| {
        let delta = crate::sync::clock_stamp::committed_edit_delta(
            path,
            Some(base),
            Some(input),
            (b"", b""),
            0,
        )?;
        if delta.entries.iter().any(|(key, edit)| {
            left.get(key).is_none_or(|entry| {
                entry.is_quarantined(now) || entry.h != edit.h || entry.del != edit.del
            })
        }) {
            return Err(inconsistency());
        }
        Ok(delta.get(STRUCTURE_KEY).is_some())
    };
    let bound_layout_edit = if equal_divergent {
        // Git can take the identical companion journal without invoking its
        // driver. This driver cannot add evidence for a changed value or layout.
        let ours_changed_layout = check_bound_delta(ours)?;
        let theirs_changed_layout = check_bound_delta(theirs)?;
        ours_changed_layout || theirs_changed_layout
    } else {
        false
    };
    let union = left.merge(&right);
    if union.entries.len() > MAX_ENTRIES {
        return Err(format!(
            "{clock_rel}: combined ledger exceeds {MAX_ENTRIES} entries"
        ));
    }
    union.serialize()?; // The ledger accompanying this merge must also fit on disk.
    let text = |v: &[u8]| -> Result<String, String> {
        String::from_utf8(normalize(v.to_vec())).map_err(|e| e.to_string())
    };
    let (base_text, ours, theirs) = (text(base)?, text(ours)?, text(theirs)?);
    let ours_hist = blobs_in_history(git, root, ours_rev, path);
    let theirs_hist = blobs_in_history(git, root, theirs_rev, path);
    let (versions, os, ts) = history_versions(git, root, &ours_hist, &theirs_hist)
        .unwrap_or_else(|| (Vec::new(), Vec::new(), Vec::new()));
    let merge_base = git_sync::merge_base(git, root, ours_rev, theirs_rev)?;
    let ancestors = merge_base
        .as_ref()
        .map(|mb| ancestor_states(git, root, mb, path))
        .unwrap_or_default();
    let ancestry = merge_base
        .as_ref()
        .and_then(|mb| git_sync::blob_sha_at(git, root, mb, path).ok().flatten())
        .and_then(|sha| cat_blob(git, root, &sha).ok())
        .and_then(|v| String::from_utf8(normalize(v)).ok());
    let (result, diags) = merge_shared_file_clocked(
        kind,
        &base_text,
        ancestry.as_deref(),
        &versions,
        &os,
        &ts,
        &ancestors,
        &ours,
        &theirs,
        &union,
    )
    .map_err(|e| e.to_string())?;
    if equal_divergent {
        // Independently clocked fields of a row can compose into a new
        // row hash. The input deltas above establish those fields; verify
        // the winning entries against the output instead of demanding a
        // stamp on each newly composed row hash.
        edit_history::RecoveredPath::verify_document(path, result.as_bytes(), &union, now, false)
            .map_err(|e| format!("{}: {e}", inconsistency()))?;
        use crate::sync::merge_by_id::{parse, skeleton_fingerprint};
        let layout = skeleton_fingerprint(&parse(kind, &result));
        if (bound_layout_edit || layout != skeleton_fingerprint(&parse(kind, &base_text)))
            && union
                .get(STRUCTURE_KEY)
                .is_none_or(|winner| winner.del || winner.is_quarantined(now) || winner.h != layout)
        {
            return Err(format!(
                "{path}: merged layout is not bound by the identical journals; run SDH sync"
            ));
        }
    }
    Ok((result, diags))
}

/// What to do with one file of the target branch.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Skip,
    Write(FileContent),
    Delete,
}

/// Where OUR side of a shared-file plan lives.
enum OursSide<'a> {
    /// The checked-out work tree: a written file is raw bytes that go through
    /// the path's clean filters like `git add` does.
    Worktree(&'a HashMap<String, String>),
    /// The blob tree of a rev (a detached publication onto a remote tip,
    /// T-000257): a written file IS an existing blob and rides through by id —
    /// hashing its content via `hash-object --path` would apply the clean
    /// filters a second time. The map is `path -> (mode, blob sha)`: the mode
    /// republishes verbatim with the blob.
    Tree(&'a BTreeMap<String, (String, String)>),
}

impl OursSide<'_> {
    fn sha(&self, path: &str) -> Option<&str> {
        match self {
            OursSide::Worktree(m) => m.get(path).map(String::as_str),
            OursSide::Tree(m) => m.get(path).map(|(_, s)| s.as_str()),
        }
    }

    fn keys(&self) -> Box<dyn Iterator<Item = &String> + '_> {
        match self {
            OursSide::Worktree(m) => Box::new(m.keys()),
            OursSide::Tree(m) => Box::new(m.keys()),
        }
    }

    /// Our version's bytes, for a merge input. Work-tree bytes come from
    /// disk; tree bytes come out of the object store.
    fn bytes(
        &self,
        git: &GitBinary,
        root: &Path,
        path: &str,
        sha: &str,
    ) -> Result<Vec<u8>, String> {
        match self {
            OursSide::Worktree(_) => Ok(read_worktree(root, path).unwrap_or_default()),
            OursSide::Tree(_) => cat_blob(git, root, sha),
        }
    }

    /// Our version as a publishable payload: bytes through the clean filters
    /// for the work tree, the existing blob id AND its mode verbatim for a
    /// tree (symlink and executable entries must not collapse to `100644`).
    fn payload(&self, root: &Path, path: &str, sha: &str) -> Option<FileContent> {
        match self {
            OursSide::Worktree(_) => read_worktree(root, path).map(FileContent::Bytes),
            OursSide::Tree(m) => {
                let (mode, _) = m.get(path)?;
                Some(FileContent::Blob {
                    sha: sha.to_string(),
                    mode: mode.clone(),
                })
            }
        }
    }
}

/// The inputs one shared-file three-way plan needs.
struct SharedPlan<'a> {
    ours: OursSide<'a>,
    /// The rev OUR history is read from — `HEAD` for a work-tree plan, the
    /// local branch tip for a detached publication.
    ours_rev: &'a str,
    /// The rev THEIR history is read from — the local ref of the target
    /// branch, or the remote tip sha for a detached publication.
    theirs_rev: &'a str,
    theirs: &'a BTreeMap<String, String>,
    base: &'a BTreeMap<String, String>,
    /// `ours_rev` and `theirs_rev` share a merge base. Not the same as an
    /// empty `base` tree: with no merge base at all the (Some,None) arm falls
    /// back to a shared historical blob, while a merge base that lacks the
    /// file makes the work-tree copy a re-add that must publish.
    has_merge_base: bool,
    approved: &'a [String],
    /// `docs/sdh_skills/` files this branch must not have rewritten at all —
    /// its owner holds an unresolved rule proposal on dev (T-000257). `None`
    /// means the proposal catalogs could not be evaluated, in which case
    /// EVERY skill path is held: the conservative answer.
    held_skills: &'a Option<BTreeSet<String>>,
    held_clocks: &'a BTreeSet<String>,
    migrate_clocks: bool,
}

impl SharedPlan<'_> {
    /// Is this path held back by a pending rule proposal of the target
    /// branch's owner? The hold sits BEFORE the ordinary matrix — it covers
    /// `ours == base`, `sole_writer`, and every other shortcut that would
    /// otherwise clobber the proposed text (T-000257).
    fn held(&self, path: &str) -> bool {
        if !path.starts_with(SKILLS_DIR) {
            return false;
        }
        match self.held_skills {
            None => true,
            Some(set) => set.contains(path),
        }
    }
}

/// Unlike a path-filtered tree read, inventory the full clock namespace so a
/// case alias or a gitlink cannot disappear from the live side of the proof.
fn clock_inventory(
    git: &GitBinary,
    root: &Path,
    rev: &str,
) -> Result<BTreeMap<String, (String, String)>, String> {
    use crate::sync::edit_clocks::CLOCKS_DIR;
    let prefix = format!("{CLOCKS_DIR}/");
    let out = git_bytes(git, root, &["ls-tree", "-r", "-z", rev], &[])?;
    let mut clocks = BTreeMap::new();
    for entry in out.split(|b| *b == 0).filter(|b| !b.is_empty()) {
        let tab = entry
            .iter()
            .position(|&byte| byte == b'\t')
            .ok_or("invalid Git tree entry")?;
        let path = &entry[tab + 1..];
        if path.eq_ignore_ascii_case(CLOCKS_DIR.as_bytes())
            || path
                .get(..prefix.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(prefix.as_bytes()))
        {
            let (meta, path) = std::str::from_utf8(entry)
                .map_err(|_| "non-UTF-8 clock path")?
                .split_once('\t')
                .expect("tree record contains tab");
            let fields: Vec<_> = meta.split_ascii_whitespace().collect();
            let [mode @ ("100644" | "100755"), "blob", oid] = fields.as_slice() else {
                return Err(format!("{rev}:{path}: not a regular clock journal"));
            };
            if !path.starts_with(&prefix) {
                return Err(format!("{rev}:{path}: aliased clock path"));
            }
            clocks.insert(path.into(), (mode.to_string(), oid.to_string()));
        }
    }
    Ok(clocks)
}

fn require_compact_addresses(git: &GitBinary, root: &Path, rev: &str) -> Result<(), String> {
    let inventory = clock_inventory(git, root, rev)?;
    if let Some(path) = inventory
        .keys()
        .find(|path| !crate::sync::edit_clocks::is_compact_address(path))
    {
        return Err(format!(
            "{rev}:{path}: obsolete or unknown compact journal address"
        ));
    }
    Ok(())
}

/// Probe a real tree, not `rev:path` (where a bad rev also looks absent).
/// The return value is a verified, immutable blob suitable for transport.
fn protocol_blob(git: &GitBinary, root: &Path, rev: &str) -> Result<Option<String>, String> {
    Ok(protocol_at(git, root, rev)?.map(|(oid, _)| oid))
}

fn protocol_at(
    git: &GitBinary,
    root: &Path,
    rev: &str,
) -> Result<Option<(String, crate::sync::edit_clocks::ProtocolFile)>, String> {
    let read = || {
        let entry = git_bytes(
            git,
            root,
            &["ls-tree", "-z", "-l", rev],
            &[PROTOCOL_PATH.into()],
        )?;
        if entry.is_empty() {
            return Ok(None);
        }
        let (meta, _) = std::str::from_utf8(&entry)
            .ok()
            .and_then(|e| e.split_once('\t'))
            .ok_or("invalid protocol tree entry")?;
        let fields: Vec<_> = meta.split_ascii_whitespace().collect();
        let ["100644" | "100755", "blob", sha, size] = fields.as_slice() else {
            return Err("not a regular protocol file".to_string());
        };
        if !size.parse::<usize>().is_ok_and(|n| n <= 16 * 1024) {
            return Err("protocol file exceeds 16 KiB".to_string());
        }
        let protocol = crate::sync::edit_clocks::parse_protocol(&cat_blob(git, root, sha)?)?;
        Ok(Some((sha.to_string(), protocol)))
    };
    read().map_err(|e| format!("{rev}:{PROTOCOL_PATH}: {e}"))
}

fn compact_at(git: &GitBinary, root: &Path, rev: &str) -> Result<bool, String> {
    Ok(protocol_at(git, root, rev)?.is_some_and(|(_, protocol)| protocol.compact()))
}

fn recovered_marker(git: &GitBinary, root: &Path, tip: &str) -> Result<Option<String>, String> {
    Ok(protocol_at(git, root, tip)?
        .filter(|(_, p)| p.chronology >= RECOVERED_CHRONOLOGY_VERSION)
        .map(|(oid, _)| oid))
}

fn enrolled_editors(structure: &ProjectStructure) -> BTreeSet<String> {
    std::iter::once(&structure.main.login)
        .chain(structure.participants.iter().map(|p| &p.login))
        .map(|login| login.to_ascii_lowercase())
        .collect()
}

fn checked_recovered_origin(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    dev_branch: &str,
) -> Result<Option<(String, ProjectStructure, edit_history::ActivationOrigin)>, String> {
    let Some(dev) = git_sync::rev_parse(git, root, &remote_ref(dev_branch))? else {
        return Ok(None);
    };
    let Some(marker) = recovered_marker(git, root, &dev)? else {
        return Ok(None);
    };
    let structure = trusted_owner_structure(db, git, repo, root, &dev)?;
    if !same_branch(&structure.main.dev_branch, dev_branch) {
        return Err("canonical branch changed; cannot verify chronology".into());
    }
    let origin =
        edit_history::ActivationOrigin::find(git, root, &dev, &marker, &structure.main.login)?;
    Ok(Some((marker, structure, origin)))
}

/// The Git driver has no DB. Use only the local branch binding recorded by
/// shared sync after validating the owner's committed structure.
const DRIVER_AUTHORITY_KEY: &str = "sdh.chronologyAuthority";

fn driver_recovered_origin(
    git: &GitBinary,
    root: &Path,
    inputs: &[&str],
) -> Result<Option<(String, ProjectStructure, edit_history::ActivationOrigin)>, String> {
    driver_origin(git, root, inputs, RECOVERED_CHRONOLOGY_VERSION)
}

fn driver_origin(
    git: &GitBinary,
    root: &Path,
    inputs: &[&str],
    minimum: u32,
) -> Result<Option<(String, ProjectStructure, edit_history::ActivationOrigin)>, String> {
    let authority = git_sync::config_get(git, root, DRIVER_AUTHORITY_KEY)?;
    if let Some((login, branch)) =
        authority
            .as_deref()
            .and_then(|s| s.split_once(' '))
            .filter(|(login, branch)| {
                ss::is_valid_request_login(login) && ss::is_valid_branch_name(branch)
            })
    {
        if let Some(tip) = git_sync::rev_parse(git, root, &remote_ref(branch))? {
            if let Some((marker, _)) =
                protocol_at(git, root, &tip)?.filter(|(_, protocol)| protocol.chronology >= minimum)
            {
                let bytes = git_sync::show_file_capped(
                    git,
                    root,
                    &tip,
                    STRUCTURE_REL_PATH,
                    ss::MAX_STRUCTURE_BYTES,
                )?
                .ok_or("canonical chronology has no owner structure; run SDH sync")?;
                let structure = ss::parse_structure(&bytes)?;
                if !same_branch(&structure.main.dev_branch, branch)
                    || !ss::logins_equal(&structure.main.login, login)
                {
                    return Err("canonical chronology authority changed; run SDH sync".into());
                }
                let origin = edit_history::ActivationOrigin::find(
                    git,
                    root,
                    &tip,
                    &marker,
                    &structure.main.login,
                )?;
                return Ok(Some((marker, structure, origin)));
            }
        }
    }
    for rev in inputs {
        if recovered_marker(git, root, rev)?.is_some() {
            return Err("no verified canonical chronology; run SDH sync".into());
        }
    }
    Ok(None)
}

fn verify_recovered_input(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    marker: &str,
    scope: Vec<String>,
    structure: &ProjectStructure,
    origin: &edit_history::ActivationOrigin,
) -> Result<(), String> {
    let proofs = recovered_proof_heads(git, root, structure)?;
    verify_recovered_input_with_proofs(git, root, tip, marker, scope, structure, origin, &proofs)
}

fn recovered_proof_heads(
    git: &GitBinary,
    root: &Path,
    structure: &ProjectStructure,
) -> Result<Vec<String>, String> {
    let branches = std::iter::once(remote_ref(&structure.main.dev_branch))
        .chain(structure.participants.iter().map(|p| remote_ref(&p.branch)))
        .collect::<Vec<_>>();
    existing_tips(git, root, &branches)
}

fn verify_recovered_input_with_proofs(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    marker: &str,
    scope: Vec<String>,
    structure: &ProjectStructure,
    origin: &edit_history::ActivationOrigin,
    proofs: &[String],
) -> Result<(), String> {
    if protocol_blob(git, root, tip)?.as_deref() != Some(marker) {
        return Err(format!(
            "{tip}: input has not received canonical chronology; run SDH sync"
        ));
    }
    let verify = |tip: &str, scope| {
        edit_history::verify_snapshot(
            git,
            root,
            tip,
            scope,
            enrolled_editors(structure),
            origin,
            proofs,
        )
    };
    let error = match verify(tip, scope.clone()) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    // A tree-identical transport join can have both bindings of the same
    // delivered edit in its local ancestry. For that exact published tree,
    // the enrolled second parent is the evidence, not the parked ancestry.
    if let Some(parent) = published_transport_parent(git, root, tip, proofs)? {
        return verify(&parent, scope);
    }
    Err(error)
}

fn published_transport_parent(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    proofs: &[String],
) -> Result<Option<String>, String> {
    let meta = git_bytes(git, root, &["show", "-s", "--format=%s%n%P", tip], &[])?;
    let meta = std::str::from_utf8(&meta).map_err(|e| e.to_string())?;
    let mut lines = meta.lines();
    if lines.next() != Some(TRANSPORT_MERGE_SUBJECT) {
        return Ok(None);
    }
    let parents = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>();
    let [_, parent] = parents.as_slice() else {
        return Ok(None);
    };
    let mut published = proofs.iter().any(|p| p == parent);
    if !published {
        for proof in proofs {
            if git_sync::is_ancestor(git, root, parent, proof)? {
                published = true;
                break;
            }
        }
    }
    if published
        && same_commit_tree(git, root, tip, parent)?
        && commits_are_ours(git, root, tip, Some(parent), true, true)?
    {
        return Ok(Some((*parent).into()));
    }
    Ok(None)
}

pub(crate) fn protocol_active_in(
    git: &GitBinary,
    root: &Path,
    revs: &[&str],
) -> Result<bool, String> {
    let mut active = false;
    for rev in revs.iter().copied().collect::<BTreeSet<_>>() {
        active |= protocol_blob(git, root, rev)?.is_some();
    }
    Ok(active)
}

pub(crate) fn verify_clock_driver_inputs(
    git: &GitBinary,
    root: &Path,
    path: &str,
    ledger: &crate::sync::edit_clocks::ClockLedger,
    ours: (&str, &[u8]),
    remotes: &[String],
    theirs: &[u8],
) -> Result<(), String> {
    use crate::sync::edit_clocks::{COMPACT_FORMAT_VERSION, MAX_BYTES};
    let compact = ledger.format == COMPACT_FORMAT_VERSION;
    if !compact {
        for tip in std::iter::once(ours.0).chain(remotes.iter().map(String::as_str)) {
            if compact_at(git, root, tip)? {
                return Err(format!("{path}: legacy journal in compact driver input"));
            }
        }
        return Ok(());
    }
    let [theirs_tip] = remotes else {
        return Err("cannot prove a compact journal with multiple incoming commits".into());
    };
    let Some((marker, structure, origin)) =
        driver_recovered_origin(git, root, &[ours.0, theirs_tip])?
    else {
        return Err("no verified compact chronology for the journal inputs".into());
    };
    if !origin.compact() {
        return Err("compact journal before chronology 3".into());
    }
    for (tip, bytes) in [ours, (theirs_tip.as_str(), theirs)] {
        if git_sync::show_file_capped(git, root, tip, path, MAX_BYTES as u64)?.as_deref()
            != Some(bytes)
        {
            return Err(format!(
                "{tip}:{path}: driver input differs from committed journal"
            ));
        }
        verify_recovered_input(
            git,
            root,
            tip,
            &marker,
            vec![ledger.file.clone()],
            &structure,
            &origin,
        )?;
    }
    Ok(())
}

fn committed_ledger(
    git: &GitBinary,
    root: &Path,
    rev: &str,
    rel: &str,
    required: bool,
) -> Result<Option<crate::sync::edit_clocks::ClockLedger>, String> {
    use crate::sync::edit_clocks::{
        compact_ledger_path, encoded_ledger_path, ledger_locations, ledger_path, read_compact,
        read_pair,
    };
    let paths: Vec<_> = ledger_locations(rel).collect();
    let tree = ls_tree_with_modes(git, root, rev, &paths)?;
    let read = |p: &str| shortcuts::read_ledger(git, root, tree.get(p), p);
    if compact_at(git, root, rev)? {
        return match read_compact(rel, read)? {
            None if required => Err(format!(
                "{rev}:{}: missing edit clocks for {rel}",
                compact_ledger_path(rel)?,
            )),
            ledger => Ok(ledger),
        };
    }
    let path = ledger_path(rel);
    let encoded = encoded_ledger_path(rel);
    let encoded = encoded.as_deref().filter(|name| tree.contains_key(*name));
    match read_pair(rel, encoded, read)? {
        None if required => Err(format!("{rev}:{path}: missing edit clocks for {rel}")),
        l => Ok(l),
    }
}

/// Inner driver inputs are synthetic: even if neither outer tip has a
/// marker, a common ancestor can carry one. Only use legacy rules when the
/// reachable history of those inputs has never touched the protocol.
pub(crate) fn legacy_virtual_base(
    git: &GitBinary,
    root: &Path,
    refs: &[&str],
) -> Result<bool, String> {
    if driver_recovered_origin(git, root, refs)?.is_some() {
        return Ok(false);
    }
    let mut args = vec!["log", "-1", "--format=%H", "--full-history"];
    args.extend_from_slice(refs);
    Ok(git_bytes(git, root, &args, &[PROTOCOL_PATH.into()])?.is_empty())
}

pub(crate) fn canonical_chronology_recovered(
    git: &GitBinary,
    root: &Path,
    refs: &[&str],
) -> Result<bool, String> {
    Ok(driver_recovered_origin(git, root, refs)?.is_some())
}

/// Branches may not have been created locally yet. Only optional refs get
/// this treatment; a bad concrete merge input must never select legacy mode.
fn existing_tips(git: &GitBinary, root: &Path, refs: &[String]) -> Result<Vec<String>, String> {
    let wanted = refs.iter().map(String::as_str).collect::<HashSet<_>>();
    let out = git_bytes(
        git,
        root,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
            "refs/remotes/origin",
        ],
        &[],
    )?;
    let mut tips: BTreeSet<String> = std::str::from_utf8(&out)
        .map_err(|e| e.to_string())?
        .lines()
        .filter_map(|s| s.split_once(' '))
        .filter(|(r, _)| wanted.contains(r))
        .map(|(_, oid)| oid.to_owned())
        .collect();
    if wanted.contains("HEAD") {
        tips.extend(git_sync::rev_parse(git, root, "HEAD")?);
    }
    Ok(tips.into_iter().collect())
}

/// Read both canonical dev refs and the checkout whose content is mirrored.
/// A missing branch is normal during delivery; a bad marker is not.
/// A checkout observation is a commit, never permission to reopen live files.
pub(crate) struct MirrorSnapshot {
    repo_id: i64,
    git: GitBinary,
    root: PathBuf,
    head: String,
    structure: ProjectStructure,
    files: Vec<String>,
}

impl MirrorSnapshot {
    pub(crate) fn require_clean_for_bug_write(&self) -> Result<(), String> {
        verify_clean_import_inputs(&self.git, &self.root, &self.head, &[BUGS_REL])
    }

    pub(crate) fn import_tasks(
        &self,
        db: &AppDb,
        repo: &Repository,
    ) -> Result<super::tasks::SyncTasksReport, String> {
        self.import(db, repo, &[TODO_REL, DONE_REL])
    }

    pub(crate) fn import_bugs(&self, db: &AppDb, repo: &Repository) -> Result<(), String> {
        self.import(db, repo, &[BUGS_REL]).map(|_| ())
    }

    pub(super) fn migrate_bugs(
        &self,
        db: &AppDb,
        repo_id: i64,
    ) -> Result<crate::models::MigrationReport, String> {
        self.require_scope(repo_id, &[BUGS_REL])?;
        let (oid, _) = pinned_mirror_file(&self.git, &self.root, &self.head, BUGS_REL)?;
        let content = oid
            .as_ref()
            .map(|oid| blob_text(&self.git, &self.root, oid))
            .transpose()?;
        let report = super::bugs::migrate_bugs_from_contents(db, repo_id, content.as_deref())?;
        if let Some(oid) = oid {
            let mut imported = ss::read_shared_import(db, repo_id);
            store_pair(&mut imported, BUGS_REL, &oid, &self.head);
            ss::write_shared_import(db, repo_id, &imported)?;
        }
        Ok(report)
    }

    fn require_scope(&self, repo_id: i64, files: &[&str]) -> Result<(), String> {
        if self.repo_id == repo_id && files.iter().all(|f| self.files.iter().any(|p| p == f)) {
            Ok(())
        } else {
            Err("mirror import requested paths outside the verified snapshot".into())
        }
    }

    fn import(
        &self,
        db: &AppDb,
        repo: &Repository,
        files: &[&str],
    ) -> Result<super::tasks::SyncTasksReport, String> {
        self.require_scope(repo.id, files)?;
        import_mirror_commit(
            db,
            &self.git,
            repo,
            &self.root,
            &self.head,
            Some(&self.structure),
            files,
        )
    }
}

const MIRROR_WAIT: &str = "chronology_wait:";
const MIRROR_PROOF: &str = "chronology_unverified:";
const MIRROR_BRANCH: &str = "chronology_branch:";

fn chronology_wait(reason: impl std::fmt::Display) -> String {
    format!("{MIRROR_WAIT}{reason}")
}

fn chronology_proof(reason: String) -> String {
    if reason.starts_with(MIRROR_WAIT) {
        reason
    } else {
        format!("{MIRROR_PROOF}{reason}")
    }
}

pub(crate) fn mirror_issue(repo: &Repository, reason: &str) -> Option<SyncIssue> {
    if let Some(branch) = reason.strip_prefix(MIRROR_BRANCH) {
        Some(repo_issue(Code::SharedCheckoutBranch, repo).target(branch))
    } else if reason.starts_with(MIRROR_WAIT) || reason.contains(edit_history::REPLAY_PENDING) {
        Some(repo_issue(Code::SharedChronologyDeferred, repo).detail(reason))
    } else if reason.starts_with(MIRROR_PROOF) {
        Some(repo_issue(Code::SharedClockDegraded, repo).detail(reason))
    } else {
        None
    }
}

pub(crate) fn chronology_for_mirror(
    db: &AppDb,
    repo: &Repository,
    files: &[&str],
) -> Result<Option<MirrorSnapshot>, String> {
    let Some(root) = repo.local_path.as_deref().map(Path::new) else {
        return Ok(None);
    };
    if !root.join(".sdh").try_exists().map_err(|e| e.to_string())?
        && !is_shared_state(&db.get_shared_state(repo.id).map_err(|e| e.to_string())?)
    {
        return Ok(None);
    }
    let git = crate::git_ops::cached_git()
        .ok_or_else(|| chronology_proof("cannot check chronology: git unavailable".into()))?;
    let head = git_sync::rev_parse(&git, root, "HEAD").map_err(chronology_proof)?;
    // Older non-activation fixtures still exercise the ordinary legacy mirror.
    // The recovered-protocol fixtures take the production proof path.
    let legacy_fixture = cfg!(test)
        && match head.as_deref() {
            Some(head) => recovered_marker(&git, root, head)?.is_none(),
            None => true,
        };
    let structure = if legacy_fixture {
        mirror_protocol(db, &git, root, repo.id, head.as_deref(), files)?
    } else {
        let head = head
            .as_deref()
            .ok_or_else(|| chronology_wait("checkout has no committed history"))?;
        let published = maintenance::require_published_at(db, &git, repo, root, head)
            .map_err(chronology_proof)?;
        let checkout_branch = current_branch(&git, root).map_err(chronology_proof)?;
        if !checkout_branch
            .as_deref()
            .is_some_and(|branch| is_enrolled_branch(&published.structure, branch))
        {
            let branch = own_branch_of(db, repo.id)
                .filter(|branch| is_enrolled_branch(&published.structure, branch));
            return Err(match branch {
                Some(branch) => format!("{MIRROR_BRANCH}{branch}"),
                None => chronology_wait("checkout is not on an enrolled branch"),
            });
        }
        verify_recovered_input_with_proofs(
            &git,
            root,
            head,
            &published.marker,
            files.iter().map(|p| (*p).to_owned()).collect(),
            &published.structure,
            &published.origin,
            &published.heads,
        )
        .map_err(chronology_proof)?;
        Some(published.structure)
    };
    match structure {
        Some(structure) => Ok(Some(MirrorSnapshot {
            repo_id: repo.id,
            git,
            root: root.to_path_buf(),
            head: head.ok_or("checkout has no committed history")?,
            structure,
            files: files.iter().map(|s| (*s).to_owned()).collect(),
        })),
        None if cfg!(test) => Ok(None),
        None => Err(chronology_wait(format!(
            "{PROTOCOL_PATH}: awaiting verified chronology in this checkout"
        ))),
    }
}

fn require_enrolled_checkout(
    git: &GitBinary,
    root: &Path,
    structure: &ProjectStructure,
) -> Result<(), String> {
    let branch = current_branch(git, root)?
        .ok_or("detached checkout; run shared sync from an enrolled branch")?;
    if is_enrolled_branch(structure, &branch) {
        Ok(())
    } else {
        Err(format!(
            "{branch}: checkout is not an enrolled shared branch"
        ))
    }
}

fn is_enrolled_branch(structure: &ProjectStructure, branch: &str) -> bool {
    same_branch(branch, &structure.main.dev_branch)
        || structure
            .participants
            .iter()
            .any(|p| same_branch(branch, &p.branch))
}

type PinnedMirrorFile = (
    Option<String>,
    Option<crate::sync::edit_clocks::ClockLedger>,
);

fn pinned_mirror_file(
    git: &GitBinary,
    root: &Path,
    head: &str,
    rel: &str,
) -> Result<PinnedMirrorFile, String> {
    let mut paths = vec![rel.into()];
    paths.extend(crate::sync::edit_clocks::ledger_locations(rel));
    let tree = ls_tree_with_modes(git, root, head, &paths)?;
    let ledger = verify_mirror_pair(git, root, rel, &tree, compact_at(git, root, head)?)?;
    let oid = match tree.get(rel) {
        None => None,
        Some((mode, oid)) if matches!(mode.as_str(), "100644" | "100755") => Some(oid.clone()),
        Some(_) => return Err(format!("{rel}: not a regular shared document")),
    };
    Ok((oid, ledger))
}

/// Read the REQ closure fence from the same verified chronology as ordinary
/// shared sync. A worktree or an arbitrary ref is not enrollment evidence.
pub(super) struct ReqClosureSnapshot {
    pub git: GitBinary,
    pub root: PathBuf,
    pub head: String,
    pub tips: BTreeMap<String, String>,
    pub own_checkout: bool,
}

impl ReqClosureSnapshot {
    pub(super) fn file_clock(
        &self,
        tip: &str,
        path: &str,
    ) -> Result<Option<crate::sync::edit_clocks::ClockEntry>, String> {
        let (_, ledger) = pinned_mirror_file(&self.git, &self.root, tip, path)?;
        Ok(ledger.and_then(|ledger| ledger.get(edit_clocks::FILE_KEY).cloned()))
    }
}

pub(super) fn req_closure_snapshot(
    db: &AppDb,
    repo: &Repository,
    root: &Path,
    files: &[String],
) -> Result<ReqClosureSnapshot, String> {
    let git = crate::git_ops::cached_git().ok_or("cannot check REQ closure: git unavailable")?;
    if !repo_ready(&git, root) {
        return Err("Git operation in progress; REQ closure deferred".into());
    }
    let head = git_sync::rev_parse(&git, root, "HEAD")?.ok_or("missing HEAD")?;
    let published = maintenance::require_published_at(db, &git, repo, root, &head)?;
    let tips = maintenance::pin_enrolled(&git, root, &published.structure)?;
    if !tips.values().eq(published.heads.iter()) {
        return Err("enrolled refs moved during REQ closure proof".into());
    }
    require_enrolled_checkout(&git, root, &published.structure)?;
    verify_recovered_input_with_proofs(
        &git,
        root,
        &head,
        &published.marker,
        files.to_vec(),
        &published.structure,
        &published.origin,
        &published.heads,
    )?;
    for tip in published.heads.iter().collect::<BTreeSet<_>>() {
        if tip != &head {
            verify_recovered_input_with_proofs(
                &git,
                root,
                tip,
                &published.marker,
                files.to_vec(),
                &published.structure,
                &published.origin,
                &published.heads,
            )?;
        }
    }
    let branch = current_branch(&git, root)?.ok_or("checkout is detached")?;
    let own_checkout = db.github_login().is_some_and(|login| {
        (ss::logins_equal(&login, &published.structure.main.login)
            && same_branch(&branch, &published.structure.main.dev_branch))
            || published
                .structure
                .participants
                .iter()
                .any(|p| ss::logins_equal(&login, &p.login) && same_branch(&branch, &p.branch))
    });
    Ok(ReqClosureSnapshot {
        git,
        root: root.to_path_buf(),
        head,
        tips,
        own_checkout,
    })
}

pub(super) fn verify_req_sender_checkout(
    git: &GitBinary,
    root: &Path,
    repo: &Repository,
) -> Result<(), String> {
    if let Some(slug) = repo.github_name.as_deref() {
        maintenance::verify_bound_origin(git, root, slug)?;
    }
    if !repo_ready(git, root) || current_branch(git, root)?.is_none() {
        return Err("sender checkout is detached or has an operation in progress".into());
    }
    Ok(())
}

/// A committed marker must be a direct, manual addition in the sender tree.
/// A merge result, a service-authored copy, a marker across an intervening
/// body edit, or an index/worktree-only marker does not constitute intent.
pub(super) fn authored_req_marker(
    git: &GitBinary,
    root: &Path,
    head: &str,
    body: &str,
    marker: &str,
) -> Result<Option<(i64, String)>, String> {
    let body_revision = git_sync::blob_sha_at(git, root, head, body)?;
    let marker_revision = git_sync::blob_sha_at(git, root, head, marker)?;
    if body_revision.is_none() || marker_revision.is_none() {
        return Ok(None);
    }
    let history = edit_history::scan_first_parent(git, root, head, &[body.into(), marker.into()])?;
    for c in history.into_iter().rev() {
        if let Some(change) = c.changes.get(marker) {
            return Ok((!c.is_service_author()
                && c.parents.len() <= 1
                && change.before.is_none()
                && change.after.as_ref().is_some_and(|b| {
                    matches!(b.mode.as_str(), "100644" | "100755")
                        && marker_revision.as_ref() == Some(&b.oid)
                })
                && git_sync::blob_sha_at(git, root, &c.oid, body)? == body_revision)
                .then_some((c.author_time, c.oid)));
        }
        if c.changes.contains_key(body) {
            return Ok(None);
        }
    }
    Ok(None)
}

fn verify_clean_import_inputs(
    git: &GitBinary,
    root: &Path,
    head: &str,
    files: &[&str],
) -> Result<(), String> {
    use crate::sync::edit_clocks::ledger_locations;
    let mut paths = vec![PROTOCOL_PATH.to_owned()];
    for &rel in files {
        paths.push(rel.to_owned());
        paths.extend(ledger_locations(rel));
    }
    let dirty = git_bytes(
        git,
        root,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignored=matching",
        ],
        &paths,
    )?;
    if let Some(record) = dirty.split(|b| *b == 0).find(|record| !record.is_empty()) {
        let path = String::from_utf8_lossy(record.get(3..).unwrap_or(record));
        return Err(format!(
            "{path}: shared edits have not been committed with their clocks; run shared sync"
        ));
    }
    let tree = ls_tree_with_modes(git, root, head, &paths)?;
    let compact = !files.is_empty() && compact_at(git, root, head)?;
    for &rel in files {
        verify_mirror_pair(git, root, rel, &tree, compact)?;
    }
    if git_sync::rev_parse(git, root, "HEAD")?.as_deref() != Some(head) {
        return Err(
            "shared checkout changed while checking the import; retry after shared sync".into(),
        );
    }
    Ok(())
}

fn verify_mirror_pair(
    git: &GitBinary,
    root: &Path,
    rel: &str,
    tree: &BTreeMap<String, (String, String)>,
    compact: bool,
) -> Result<Option<crate::sync::edit_clocks::ClockLedger>, String> {
    use crate::sync::edit_clocks::{ledger_path, read_for_layout};
    let ledger_path = ledger_path(rel);
    let ledger = read_for_layout(rel, compact, |p| {
        shortcuts::read_ledger(git, root, tree.get(p), p)
    })?;
    let content = tree.get(rel);
    let Some(ledger) = ledger else {
        return if content.is_some() {
            Err(format!(
                "{rel}: missing edit clocks ({ledger_path}); run shared sync"
            ))
        } else {
            Ok(None)
        };
    };
    let now = unix_now();
    ledger.require_unfrozen(now)?;
    if ledger
        .entries
        .values()
        .any(edit_history::is_recovered_entry)
    {
        let bytes = match content {
            Some((mode, oid)) if matches!(mode.as_str(), "100644" | "100755") => {
                cat_blob(git, root, oid)?
            }
            Some(_) => return Err(format!("{rel}: not a regular shared document")),
            None => Vec::new(),
        };
        edit_history::RecoveredPath::verify_document(rel, &bytes, &ledger, now, true)?;
    }
    Ok(Some(ledger))
}

fn mirror_protocol(
    db: &AppDb,
    git: &GitBinary,
    root: &Path,
    repo_id: i64,
    head: Option<&str>,
    files: &[&str],
) -> Result<Option<ProjectStructure>, String> {
    let checkout_active = match head {
        Some(head) => protocol_blob(git, root, head)?.is_some(),
        None => false,
    };
    require_committed_worktree_marker(git, root)?;
    let dev = ss::read_shared_import(db, repo_id)
        .pinned_dev_branch
        .or_else(|| {
            db.get_shared_state(repo_id)
                .ok()
                .filter(|s| s.shared_mode && s.shared_role.as_deref() == Some("main"))
                .and_then(|_| own_branch_of(db, repo_id))
        })
        .unwrap_or_else(|| "dev".to_string());
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    if let Some((marker, structure, origin)) = checked_recovered_origin(db, git, &repo, root, &dev)?
    {
        let head = head.ok_or("checkout has no committed history; run shared sync")?;
        require_enrolled_checkout(git, root, &structure)?;
        if protocol_blob(git, root, head)?.as_deref() != Some(marker.as_str()) {
            return Err(format!(
                "{PROTOCOL_PATH}: checkout has not received canonical chronology; run shared sync"
            ));
        }
        verify_recovered_input(
            git,
            root,
            head,
            &marker,
            files.iter().map(|p| (*p).to_owned()).collect(),
            &structure,
            &origin,
        )?;
        return Ok(Some(structure));
    }
    if let Some(head) = head {
        if recovered_marker(git, root, head)?.is_some() {
            return Err(format!(
                "{PROTOCOL_PATH}: no verified canonical marker; run shared sync"
            ));
        }
    }
    if checkout_active {
        if let Some(tip) = git_sync::rev_parse(git, root, &remote_ref(&dev))? {
            let marker = protocol_blob(git, root, &tip)?;
            let have_structure = marker.is_some()
                && git_sync::blob_sha_at(git, root, &tip, STRUCTURE_REL_PATH)?.is_some();
            if let Some(marker) = marker.filter(|_| have_structure) {
                let structure = trusted_owner_structure(db, git, &repo, root, &tip)?;
                if history_replay_available(git, root, &tip, &structure.main.login)? {
                    let origin = edit_history::ActivationOrigin::find(
                        git,
                        root,
                        &tip,
                        &marker,
                        &structure.main.login,
                    )?;
                    let head = head.ok_or("checkout has no committed history; run shared sync")?;
                    if !same_branch(&dev, &structure.main.dev_branch)
                        || protocol_blob(git, root, head)?.as_ref() != Some(&marker)
                    {
                        return Err(format!(
                            "{PROTOCOL_PATH}: checkout does not match canonical chronology"
                        ));
                    }
                    require_enrolled_checkout(git, root, &structure)?;
                    verify_recovered_input(
                        git,
                        root,
                        head,
                        &marker,
                        files.iter().map(|p| (*p).to_owned()).collect(),
                        &structure,
                        &origin,
                    )?;
                    return Ok(Some(structure));
                }
            }
        }
        return Err(format!(
            "{PROTOCOL_PATH}: no verified canonical chronology; run shared sync"
        ));
    }
    let tips = existing_tips(git, root, &[local_ref(&dev), remote_ref(&dev)])?;
    let canonical_active = protocol_active_in(
        git,
        root,
        &tips.iter().map(String::as_str).collect::<Vec<_>>(),
    )?;
    if canonical_active {
        return Err(format!(
            "{PROTOCOL_PATH}: checkout has not received the active chronology; run shared sync"
        ));
    }
    Ok(None)
}

/// Independent mirror entry points can run before the shared sync classifies
/// an interrupted activation. A worktree-only marker must not select either
/// the active or the legacy import rules.
pub(super) fn require_committed_worktree_marker(
    git: &GitBinary,
    root: &Path,
) -> Result<(), String> {
    match std::fs::symlink_metadata(root.join(PROTOCOL_PATH)) {
        Ok(_) if git_sync::blob_sha_at(git, root, "HEAD", PROTOCOL_PATH)?.is_none() => {
            Err(chronology_wait(format!(
                "{PROTOCOL_PATH}: activation is not committed in this checkout"
            )))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{PROTOCOL_PATH}: {e}")),
    }
}

/// Read and validate both halves before either the ledger or the content
/// enters the plan. None is a genuinely absent pair, not a failed read.
fn planned_clock(
    git: &GitBinary,
    root: &Path,
    ctx: &SharedPlan,
    path: &str,
    artifact: Option<&str>,
    active: (bool, bool),
    compact: bool,
) -> Result<Option<(crate::sync::edit_clocks::ClockLedger, Option<FileContent>)>, String> {
    use crate::sync::edit_clocks::{
        ledger_path, read_compact, read_pair, read_worktree_file, ClockLedger,
        COMPACT_FORMAT_VERSION, MAX_BYTES,
    };
    let blob = |sha: &str| git_sync::blob_capped(git, root, sha, MAX_BYTES as u64);
    let source = |path: &str| -> Result<Option<Vec<u8>>, String> {
        match &ctx.ours {
            OursSide::Worktree(_) => read_worktree_file(root, path, Some(MAX_BYTES)),
            OursSide::Tree(tree) => {
                if let Some((mode, sha)) = tree.get(path) {
                    if !matches!(mode.as_str(), "100644" | "100755") {
                        return Err("source ledger is not a regular file".into());
                    }
                    blob(sha).map(Some)
                } else {
                    Ok(None)
                }
            }
        }
    };
    let dest = |path: &str| ctx.theirs.get(path).map(|sha| blob(sha)).transpose();
    let ours_bytes = source(path)?;
    let theirs_bytes = dest(path)?;
    let check = |l: Option<ClockLedger>, side, required| match l {
        None if required => Err(format!(
            "missing edit clocks on {side} for {}",
            artifact.unwrap_or(path)
        )),
        l => Ok(l),
    };
    let ours_required = active.0
        && artifact.is_some_and(|rel| ctx.ours.sha(rel).is_some() || ctx.base.contains_key(rel));
    let theirs_required = active.1
        && artifact.is_some_and(|rel| ctx.theirs.contains_key(rel) || ctx.base.contains_key(rel));
    let parse = |bytes: Option<&[u8]>, location: &str| {
        bytes
            .map(|b| {
                let ledger = ClockLedger::parse_at(b, location)?;
                if (ledger.format == COMPACT_FORMAT_VERSION) != compact {
                    return Err(format!("{location}: wrong chronology for journal"));
                }
                Ok(ledger)
            })
            .transpose()
    };
    let (ours, theirs) = if let Some(rel) = artifact {
        let encoded = (path != ledger_path(rel)).then_some(path);
        let left = |p: &str| {
            if p == path {
                parse(ours_bytes.as_deref(), p)
            } else {
                parse(source(p)?.as_deref(), p)
            }
        };
        let right = |p: &str| {
            if p == path {
                parse(theirs_bytes.as_deref(), p)
            } else {
                parse(dest(p)?.as_deref(), p)
            }
        };
        if compact {
            (read_compact(rel, left), read_compact(rel, right))
        } else {
            (
                read_pair(rel, encoded, left),
                read_pair(rel, encoded, right),
            )
        }
    } else {
        (
            parse(ours_bytes.as_deref(), path),
            parse(theirs_bytes.as_deref(), path),
        )
    };
    let ours = check(
        ours.map_err(|e| format!("source clock ledger: {e}"))?,
        "source",
        ours_required,
    )?;
    let theirs = check(
        theirs.map_err(|e| format!("destination clock ledger: {e}"))?,
        "destination",
        theirs_required,
    )?;
    // The scoped remote REQ writer moves document and journal together.
    // Generic publication must never replicate the journal by itself.
    if [ours.as_ref(), theirs.as_ref()]
        .into_iter()
        .flatten()
        .any(|ledger| req_lanes::in_docs(&ledger.file))
    {
        return Ok(None);
    }
    let merged = match (ours, theirs) {
        (Some(lo), Some(lt)) if lo.file == lt.file => lo.merge(&lt),
        (Some(lo), Some(lt)) => {
            return Err(format!(
                "incompatible ledgers for {} and {}",
                lo.file, lt.file
            ));
        }
        (Some(ledger), None) | (None, Some(ledger)) => ledger,
        (None, None) => return Ok(None),
    };
    if let Some(rel) = artifact.filter(|_| active.0 || active.1) {
        if ctx.ours.sha(rel) != ctx.theirs.get(rel).map(String::as_str)
            && !merged.quarantined_keys(unix_now()).is_empty()
        {
            let source = ctx
                .ours
                .sha(rel)
                .map(|sha| ctx.ours.bytes(git, root, rel, sha))
                .transpose()?;
            let dest = ctx
                .theirs
                .get(rel)
                .map(|sha| cat_blob(git, root, sha))
                .transpose()?;
            crate::sync::clock_stamp::check_frozen(
                kind_for_path(rel),
                source.as_deref(),
                dest.as_deref(),
                &merged,
                unix_now(),
            )?;
        }
    }
    let text = merged.serialize()?;
    let change = (Some(text.as_bytes()) != theirs_bytes.as_deref())
        .then(|| FileContent::Bytes(text.into_bytes()));
    Ok(Some((merged, change)))
}

/// The shared planner: decides one FileChange per path that differs between
/// OUR version and THEIR tree, using the merge base to tell a stale copy of
/// ours from a re-add and to never clobber foreign work (T-000257). Task
/// files (`todo.md` / `done.md` / `bug-reports.md`) merge by id — per row the
/// last state both histories held, with the last blob both held, else the
/// merge-base's, else nothing.
fn shared_plan_changes(
    git: &GitBinary,
    root: &Path,
    ctx: &SharedPlan,
    clock_diags: &mut Vec<String>,
) -> Result<Vec<FileChange>, String> {
    let mut all: BTreeSet<String> = ctx.ours.keys().cloned().collect();
    all.extend(ctx.theirs.keys().cloned());
    let mut compact = false;
    if let Some((marker, structure, origin)) =
        driver_recovered_origin(git, root, &[ctx.ours_rev, ctx.theirs_rev])?
    {
        let scope = plumb_pathspec(
            Role::Contributor,
            "",
            all.iter()
                .any(|path| path_in_specs(path, &[SPECS_DIR.into()])),
        );
        for rev in [ctx.ours_rev, ctx.theirs_rev] {
            let tip = git_sync::rev_parse(git, root, rev)?.ok_or("shared plan input moved")?;
            verify_recovered_input(git, root, &tip, &marker, scope.clone(), &structure, &origin)?;
        }
        compact = origin.compact();
    }
    // Spec D1a: the chronology flag rides the refs — once `.sdh/protocol.json`
    // is in either input tree, resolution is clocked and the positional
    // fallback is abolished. Pre-activation nothing changes below.
    use crate::sync::edit_clocks::{
        compact_ledger_path, encoded_ledger_path, ledger_path, ClockLedger, CLOCKS_DIR,
    };
    let active = (
        protocol_blob(git, root, ctx.ours_rev)?.is_some(),
        protocol_blob(git, root, ctx.theirs_rev)?.is_some(),
    );
    let chronology = active.0 || active.1;

    let mut changes: Vec<FileChange> = Vec::new();
    let clock_prefix = format!("{CLOCKS_DIR}/");
    let mut clock_owners = BTreeMap::new();
    let mut locations = BTreeMap::new();
    let mut retired = BTreeSet::new();
    let mut held = BTreeSet::new();
    if compact {
        let mut paths_by_oid = BTreeMap::<&str, Vec<&str>>::new();
        let mut insert = |path: &str| -> Result<(), String> {
            let clock = compact_ledger_path(path)?;
            if let Some(old) = clock_owners.insert(clock.clone(), path.to_owned()) {
                if old != path {
                    return Err(format!("{clock}: colliding compact journal owners"));
                }
            }
            locations.insert(path.to_owned(), clock);
            Ok(())
        };
        for path in &all {
            if kind_for_path(path).is_some() || uses_whole_file_clock(path) {
                insert(path)?;
            } else if path.starts_with(&clock_prefix) {
                // A tombstoned artifact may be found only through its ledger.
                match &ctx.ours {
                    OursSide::Tree(tree) => {
                        if let Some((mode, oid)) = tree.get(path) {
                            if !matches!(mode.as_str(), "100644" | "100755") {
                                return Err(format!("{path}: not a regular ledger"));
                            }
                            paths_by_oid.entry(oid).or_default().push(path);
                        }
                    }
                    OursSide::Worktree(_) => {
                        if let Some(bytes) = crate::sync::edit_clocks::read_worktree_file(
                            root,
                            path,
                            Some(crate::sync::edit_clocks::MAX_BYTES),
                        )? {
                            insert(&ClockLedger::parse_at(&bytes, path)?.file)?;
                        }
                    }
                }
                if let Some(oid) = ctx.theirs.get(path) {
                    let paths = paths_by_oid.entry(oid).or_default();
                    if paths.last().copied() != Some(path.as_str()) {
                        paths.push(path);
                    }
                }
            }
        }
        edit_history::visit_journal_blobs(git, root, &paths_by_oid, |path, _, bytes| {
            insert(&ClockLedger::parse_at(bytes, path)?.file)
        })?;
    }
    for (legacy, mut owners) in legacy_clock_owners(all.iter().chain(ctx.base.keys()))
        .into_iter()
        .filter(|_| !compact)
    {
        if owners
            .iter()
            .any(|owner| encoded_ledger_path(owner).is_some())
            && all.contains(&legacy)
        {
            // The only evidence for a deleted artifact's name can be its
            // legacy register. Include each proven owner, even if its file
            // isn't present in either tree.
            use crate::sync::edit_clocks::{read_worktree_file, MAX_BYTES};
            let left = match &ctx.ours {
                OursSide::Worktree(_) => read_worktree_file(root, &legacy, Some(MAX_BYTES))
                    .and_then(|b| b.map(|b| ClockLedger::parse_at(&b, &legacy)).transpose()),
                OursSide::Tree(tree) => {
                    shortcuts::read_ledger(git, root, tree.get(&legacy), &legacy)
                }
            };
            let right = ctx
                .theirs
                .get(&legacy)
                .map(|sha| {
                    let bytes = git_sync::blob_capped(git, root, sha, MAX_BYTES as u64)?;
                    ClockLedger::parse_at(&bytes, &legacy)
                })
                .transpose();
            for evidence in [left, right] {
                match evidence {
                    Ok(Some(ledger)) => {
                        owners.insert(ledger.file);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        held.insert(legacy.clone());
                        clock_diags.push(format!("{legacy}: {e}; content and ledgers held"));
                    }
                }
            }
        }
        let legacy_held = held.contains(&legacy);
        if !ctx.migrate_clocks && owners.len() > 1 {
            report_legacy_collision(clock_diags, &legacy, &owners);
            held.insert(legacy.clone());
        }
        for owner in owners {
            let mut write_to = legacy.clone();
            if let Some(encoded) = encoded_ledger_path(&owner) {
                if ctx.migrate_clocks {
                    retired.insert(legacy.clone());
                    if legacy_held {
                        held.insert(encoded.clone());
                    }
                    write_to = encoded;
                } else if all.contains(&encoded) {
                    clock_diags.push(format!(
                        "{owner}: encoded clock writes require compatible writers"
                    ));
                    held.insert(legacy.clone());
                    held.insert(encoded);
                }
            }
            locations.insert(owner.clone(), write_to.clone());
            clock_owners.insert(write_to, owner);
        }
    }
    let clocks: BTreeSet<_> = all
        .iter()
        .filter(|p| p.starts_with(&clock_prefix))
        .cloned()
        .chain(
            (chronology || ctx.migrate_clocks)
                .then_some(clock_owners.keys())
                .into_iter()
                .flatten()
                .cloned(),
        )
        .collect();
    let mut unions = BTreeMap::new();
    for clock in clocks {
        if held.contains(&clock)
            || retired.contains(&clock)
            || (!ctx.migrate_clocks && clock.starts_with(".sdh/edit-clocks/v2/"))
        {
            continue;
        }
        let artifact = clock_owners.get(&clock).map(String::as_str);
        if artifact.is_some_and(|p| ctx.held(p) || ctx.held_clocks.contains(p))
            || ctx.held_clocks.contains(&clock)
            || artifact.is_some_and(|p| ctx.held_clocks.contains(&ledger_path(p)))
        {
            continue;
        }
        match planned_clock(git, root, ctx, &clock, artifact, active, compact) {
            Ok(Some((ledger, change))) => {
                unions.insert(clock.clone(), ledger);
                if let Some(content) = change {
                    changes.push(FileChange {
                        rel_path: clock.into(),
                        content: Some(content),
                    });
                }
            }
            Ok(None) => {}
            Err(e) => {
                clock_diags.push(format!("{clock}: {e}; content and ledger held"));
                held.insert(clock);
            }
        }
    }
    for path in &all {
        let clock = locations
            .get(path)
            .cloned()
            .unwrap_or_else(|| ledger_path(path));
        if is_excluded_file(path)
            || ctx.held(path)
            || path.starts_with(&clock_prefix)
            || held.contains(&clock)
            || ctx.held_clocks.contains(&clock)
            || ctx.held_clocks.contains(path)
        {
            continue;
        }
        let union = || {
            unions
                .get(&clock)
                .cloned()
                .unwrap_or_else(|| ClockLedger::new(path))
        };
        let wt = ctx.ours.sha(path);
        let br = ctx.theirs.get(path).map(String::as_str);
        let merge_base_blob = ctx.base.get(path).map(String::as_str);
        // The version both sides last had; only looked up for a file that
        // differs (equal files need no base).
        let hist: Option<(Vec<String>, Vec<String>)> = if wt != br {
            let ours = blobs_in_history(git, root, ctx.ours_rev, path);
            let theirs = if ours.is_empty() {
                Vec::new()
            } else {
                blobs_in_history(git, root, ctx.theirs_rev, path)
            };
            Some((ours, theirs))
        } else {
            None
        };
        let common = hist
            .as_ref()
            .and_then(|(o, t)| if o.is_empty() { None } else { common_of(o, t) });
        let bs: Option<&str> = common.as_deref().or(merge_base_blob);
        // T-000273: the file-level clock verdict for whole-file artifacts.
        // Loaded only for a file that differs — equal files need nothing —
        // and only post-activation; sole-writer paths keep their ownership
        // semantics, which the spec places outside LWW. `None` means no
        // stamp evidence and the positional arms below decide as before.
        let fclock: Option<crate::sync::edit_clocks::ClockEntry> =
            if chronology && wt != br && uses_whole_file_clock(path) && !sole_writer(path) {
                union().get(crate::sync::edit_clocks::FILE_KEY).cloned()
            } else {
                None
            };
        let plan = match (wt, br) {
            (Some(w), Some(b)) => {
                if w == b {
                    Plan::Skip
                } else if let Some(kind) = kind_for_path(path) {
                    let ours = normalize(ctx.ours.bytes(git, root, path, w)?);
                    let theirs = normalize(cat_blob(git, root, b)?);
                    let base = match bs {
                        Some(s) => normalize(cat_blob(git, root, s)?),
                        None => Vec::new(),
                    };
                    // T-000255: a row whose histories only share absences is
                    // ambiguous; the real merge-base's copy is its base — the
                    // fork holding the row makes the deletion newer, the fork
                    // without it (or no merge-base) makes a re-add newer.
                    let ancestry = match merge_base_blob {
                        Some(m) if bs == Some(m) => {
                            std::str::from_utf8(&base).ok().map(str::to_owned)
                        }
                        Some(m) => cat_blob(git, root, m)
                            .ok()
                            .and_then(|v| String::from_utf8(normalize(v)).ok()),
                        None => None,
                    };
                    // T-000260/D5b: the file's timeline behind the
                    // merge-base feeds the stale check — a remote holding a
                    // state that predates the merge-base's own is refused,
                    // not silently installed. Computed only for a file that
                    // actually merges (the history lookup already ran).
                    let ancestors = if ctx.has_merge_base {
                        git_sync::merge_base(git, root, ctx.ours_rev, ctx.theirs_rev)
                            .ok()
                            .flatten()
                            .map(|mb| ancestor_states(git, root, &mb, path))
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    // Each row gets its own base from the two histories.
                    let hv = hist
                        .as_ref()
                        .filter(|(o, t)| !o.is_empty() && !t.is_empty())
                        .and_then(|(o, t)| history_versions(git, root, o, t));
                    let merged = if chronology {
                        // T-000267/D1a: post-activation every tie resolves by
                        // the union ledger's UTC stamps. The history machinery
                        // still feeds the per-entity bases (what "changed"
                        // means); the stamps decide who won — position never
                        // does. Absent history is fine here: stamps need no
                        // ancestry, so the positional fallback split is gone.
                        let (versions, os, ts) =
                            hv.unwrap_or_else(|| (Vec::new(), Vec::new(), Vec::new()));
                        let union = union();
                        match (
                            std::str::from_utf8(&base),
                            std::str::from_utf8(&ours),
                            std::str::from_utf8(&theirs),
                        ) {
                            (Ok(b), Ok(o), Ok(t)) => merge_shared_file_clocked(
                                kind,
                                b,
                                ancestry.as_deref(),
                                &versions,
                                &os,
                                &ts,
                                &ancestors,
                                o,
                                t,
                                &union,
                            )
                            .map(|(text, diags)| {
                                clock_diags
                                    .extend(diags.into_iter().map(|d| format!("{}: {}", path, d)));
                                text
                            }),
                            _ => merge_shared_bytes(kind, &base, &ours, &theirs),
                        }
                    } else {
                        let per_entity = hv.and_then(|(versions, os, ts)| {
                            let (b, o, t) = (
                                std::str::from_utf8(&base).ok()?,
                                std::str::from_utf8(&ours).ok()?,
                                std::str::from_utf8(&theirs).ok()?,
                            );
                            Some(merge_shared_file_with_ancestors(
                                kind,
                                b,
                                ancestry.as_deref(),
                                &versions,
                                &os,
                                &ts,
                                &ancestors,
                                o,
                                t,
                            ))
                        });
                        match per_entity {
                            Some(r) => r,
                            None => merge_shared_bytes(kind, &base, &ours, &theirs),
                        }
                    };
                    match merged {
                        Ok(m) if m.as_bytes() == theirs.as_slice() => Plan::Skip,
                        // Merged bytes are NEW content, not an existing blob.
                        Ok(m) => Plan::Write(FileContent::Bytes(m.into_bytes())),
                        Err(e) if chronology || e == MergeError::UnprovenStructure => {
                            clock_diags.push(format!("{path}: {e}; content and ledger held"));
                            changes.retain(|c| c.rel_path != Path::new(&clock));
                            continue;
                        }
                        // Not text: leave the branch's copy alone.
                        Err(_) => Plan::Skip,
                    }
                } else if let Some(entry) = fclock.as_ref() {
                    // T-000273: post-activation whole-file content resolves
                    // by the clock winner, never by the positional shortcuts.
                    let obytes = ctx.ours.bytes(git, root, path, w)?;
                    let tbytes = cat_blob(git, root, b)?;
                    match file_winner(entry, Some(&obytes), Some(&tbytes)) {
                        // The file should not exist at all — propagate the
                        // deletion into the branch.
                        FileWinner::Tombstone => Plan::Delete,
                        FileWinner::OursHolds => ctx
                            .ours
                            .payload(root, path, w)
                            .map_or(Plan::Skip, Plan::Write),
                        FileWinner::TheirsHolds => Plan::Skip,
                        FileWinner::NeitherHolds => {
                            clock_diags.push(format!(
                                "{}: neither side holds the clock-winning content; the branch copy stands until the winner propagates",
                                path
                            ));
                            Plan::Skip
                        }
                    }
                } else if Some(w) == bs && !sole_writer(path) {
                    // Unchanged on our side: the branch's version stands —
                    // unless the path is ours outright, where drift (a
                    // released proposal's text, a stray edit) is repaired
                    // back to canon rather than left standing (T-000257).
                    Plan::Skip
                } else if Some(b) == bs || sole_writer(path) {
                    ctx.ours
                        .payload(root, path, w)
                        .map_or(Plan::Skip, Plan::Write)
                } else {
                    // The branch holds a version this checkout never had: newer
                    // foreign work, never clobbered.
                    Plan::Skip
                }
            }
            (Some(w), None) => {
                // The branch deleted the file and we still hold bytes — a
                // stale copy, unless the file was re-created AFTER the
                // deletion reached this checkout. The merge base tells them
                // apart: when the branch's deletion is an ancestor of HEAD,
                // the file is absent at the base, so its presence here is
                // fresh work and must publish — the empty `.ack/<key>`
                // markers re-dropped after a revision reset are the standing
                // case. `common` (a shared blob) is the fallback only where
                // the histories share no merge base at all.
                let stale_base = if ctx.has_merge_base {
                    merge_base_blob
                } else {
                    bs
                };
                // A sole-writer path is ours outright: the branch deleting
                // its canon copy is drift to repair, not a retraction to
                // honor — same precedence as the ours-unchanged shortcut.
                if let Some(entry) = fclock.as_ref() {
                    // T-000273: the ping-pong kill. A tombstone winner means
                    // the file was deleted fleet-wide AFTER this copy's last
                    // edit — publishing it would restart the oscillation the
                    // lensa_code_server archaeology documented (30 rounds on
                    // REQ-018). The copy is held back, loudly; the deletion
                    // itself reaches this work tree through the branch merge.
                    let obytes = ctx.ours.bytes(git, root, path, w)?;
                    match file_winner(entry, Some(&obytes), None) {
                        FileWinner::OursHolds => ctx
                            .ours
                            .payload(root, path, w)
                            .map_or(Plan::Skip, Plan::Write),
                        FileWinner::Tombstone => {
                            clock_diags.push(format!(
                                "{}: deleted fleet-wide newer than this copy's last edit; the local copy is held back from publishing",
                                path
                            ));
                            Plan::Skip
                        }
                        _ => {
                            clock_diags.push(format!(
                                "{}: this copy is superseded by a newer fleet version; not publishing",
                                path
                            ));
                            Plan::Skip
                        }
                    }
                } else if Some(w) == stale_base && !sole_writer(path) {
                    Plan::Skip
                } else {
                    ctx.ours
                        .payload(root, path, w)
                        .map_or(Plan::Skip, Plan::Write)
                }
            }
            (None, Some(b)) => {
                // T-000273: post-activation the clock verdict precedes every
                // positional rule. A tombstone winner propagates the deletion
                // into the branch — the dev→participant channel whose absence
                // the REQ-065 archaeology documented. A live winner means the
                // file is alive fleet-wide: foreign work stands, and even the
                // approved-request shortcut must not delete a legitimate
                // post-closure re-add.
                if let Some(entry) = fclock.as_ref() {
                    let tbytes = cat_blob(git, root, b)?;
                    match file_winner(entry, None, Some(&tbytes)) {
                        FileWinner::Tombstone => Plan::Delete,
                        FileWinner::NeitherHolds => {
                            clock_diags.push(format!(
                                "{}: the branch copy is superseded by a newer fleet version; it stands until the winner propagates",
                                path
                            ));
                            Plan::Skip
                        }
                        _ => Plan::Skip,
                    }
                } else if is_approved_request(path, ctx.approved) {
                    Plan::Delete
                } else {
                    // We deleted it iff the branch is a pure follower of this
                    // path's history with us: every blob it ever held is a
                    // subsequence of ours, so its current copy is a version WE
                    // delivered and later retracted — a file born after the fork
                    // that reached the branch through our own deliveries counts
                    // the same (T-000257 could not see it behind the merge base).
                    // A byte-identical re-add is NOT a follower: the re-add commit
                    // is an extra entry in the branch's history ours never had,
                    // so the foreign work lives on (the A/D guard, T-000257; the
                    // re-dropped `.ack/` markers of T-000245).
                    let follows = hist.as_ref().is_some_and(|(o, t)| {
                        !o.is_empty()
                            && t.first().map(String::as_str) == Some(b)
                            && is_subsequence(t, o)
                    });
                    if follows {
                        Plan::Delete
                    } else {
                        Plan::Skip
                    }
                }
            }
            (None, None) => Plan::Skip,
        };
        let plan = if chronology && wt.is_some() != br.is_some() {
            if let Some(kind) = kind_for_path(path) {
                let union = union();
                let data = if let Some(w) = wt {
                    ctx.ours.bytes(git, root, path, w)?
                } else {
                    cat_blob(git, root, br.unwrap())?
                };
                let keep = matches!(plan, Plan::Write(_)) || (br.is_some() && plan == Plan::Skip);
                match shortcuts::single_side(kind, &data, &union, keep)? {
                    Some(None) if br.is_some() => Plan::Delete,
                    Some(None) => Plan::Skip,
                    Some(Some(v)) if br.is_some() && v == data => Plan::Skip,
                    Some(Some(v)) => Plan::Write(FileContent::Bytes(v)),
                    None => plan,
                }
            } else {
                plan
            }
        } else {
            plan
        };
        match plan {
            Plan::Skip => {}
            Plan::Write(content) => changes.push(FileChange {
                rel_path: PathBuf::from(path),
                content: Some(content),
            }),
            Plan::Delete => changes.push(FileChange {
                rel_path: PathBuf::from(path),
                content: None,
            }),
        }
    }
    Ok(changes)
}

/// Commit our version of the shared files into `branch` (a local branch that is
/// not checked out). Task files (`todo.md` / `done.md` / `bug-reports.md`) are
/// merged by id (ours = the work tree, theirs = the branch, base = per row the
/// last state of that row both histories held, with the last blob of the file
/// both held, else the file at the merge-base, else nothing as the fallback for
/// structure: a row that is in the base but missing on one side was deleted
/// there and stays deleted). Every other file is a three-way copy with the same
/// base: the work tree wins only when we changed the file since the base AND
/// the branch is still at the base (a version this checkout never had is newer
/// foreign work and is never clobbered; the owner's own
/// `.sdh/project.json` and rule files are exempt). A file we deleted (the
/// branch still holds the version we last had) is deleted from the branch, and
/// so is the request file of an approved participant. A file the branch deleted
/// is not resurrected unless we changed it. Files outside `pathspec` are never
/// touched; the caller leaves the managed root files out of it.
#[cfg(test)]
fn plumb_into_branch(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    pathspec: &[String],
    login: &str,
    approved: &[String],
    held_skills: &Option<BTreeSet<String>>,
    clock_diags: &mut Vec<String>,
) -> Result<BranchCommit, String> {
    plumb_worktree(
        git,
        root,
        branch,
        pathspec,
        login,
        approved,
        held_skills,
        &BTreeSet::new(),
        false,
        clock_diags,
    )
}

fn plumb_worktree(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    pathspec: &[String],
    login: &str,
    approved: &[String],
    held_skills: &Option<BTreeSet<String>>,
    held_clocks: &BTreeSet<String>,
    migrate_clocks: bool,
    clock_diags: &mut Vec<String>,
) -> Result<BranchCommit, String> {
    let tip = git_sync::rev_parse(git, root, &local_ref(branch))?
        .ok_or_else(|| format!("branch '{branch}' disappeared before publication"))?;
    let Some(new) = worktree_commit_on_tip(
        git,
        root,
        &tip,
        pathspec,
        login,
        approved,
        held_skills,
        held_clocks,
        migrate_clocks,
        clock_diags,
    )?
    else {
        return Ok(BranchCommit::NothingToCommit);
    };
    Ok(
        if git_sync::transport::advance(git, root, branch, Some(&tip), &new)? {
            BranchCommit::Committed { sha: new }
        } else {
            BranchCommit::RefMoved
        },
    )
}

fn worktree_commit_on_tip(
    git: &GitBinary,
    root: &Path,
    refname: &str,
    pathspec: &[String],
    login: &str,
    approved: &[String],
    held_skills: &Option<BTreeSet<String>>,
    held_clocks: &BTreeSet<String>,
    migrate_clocks: bool,
    clock_diags: &mut Vec<String>,
) -> Result<Option<String>, String> {
    let base_rev = git_sync::merge_base(git, root, "HEAD", &refname)?;
    let br_tree = ls_tree(git, root, &refname, pathspec)?;
    let base_tree = match &base_rev {
        Some(b) => ls_tree(git, root, b, pathspec)?,
        None => BTreeMap::new(),
    };
    let existing: Vec<String> = ls_files(git, root, pathspec)?
        .into_iter()
        .filter(|f| !is_excluded_file(f))
        .filter(|f| {
            std::fs::symlink_metadata(root.join(f))
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let wt_sha = hash_files(git, root, &existing)?;

    let ctx = SharedPlan {
        ours: OursSide::Worktree(&wt_sha),
        ours_rev: "HEAD",
        theirs_rev: &refname,
        theirs: &br_tree,
        base: &base_tree,
        has_merge_base: base_rev.is_some(),
        approved,
        held_skills,
        held_clocks,
        migrate_clocks,
    };
    let mut changes = shared_plan_changes(git, root, &ctx, clock_diags)?;
    // T-000244: rule hand-back markers this branch still tracks leave it as
    // deletions. The content exclusions above keep a marker out of every other
    // plan; here the branch's own markers are enumerated directly, because a
    // contributor's / pending helper's pathspec does not name `docs/sdh_skills/`
    // at all. This is the narrow exception shared by every role, and it only
    // ever deletes — a marker is never written into a branch by this pass.
    for path in ls_tree(git, root, &refname, &[SKILLS_DIR.to_string()])?
        .keys()
        .filter(|p| is_excluded_file(p))
    {
        changes.push(FileChange {
            rel_path: PathBuf::from(path),
            content: None,
        });
    }
    if changes.is_empty() {
        return Ok(None);
    }
    let (subject, body) = commit_message(login);
    git_sync::commit_files_onto_rev(
        git,
        root,
        &refname,
        &changes,
        &format!("{}\n\n{}", subject, body),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
}

// ---------------------------------------------------------------------------
// T-000221: import what arrived by commit (spec R11, R14)
// ---------------------------------------------------------------------------

const TODO_REL: &str = "docs/todo.md";
const DONE_REL: &str = "docs/done.md";
const BUGS_REL: &str = "docs/bug-reports.md";
/// The task files whose committed content is imported as truth.
const IMPORT_FILES: [&str; 3] = [TODO_REL, DONE_REL, BUGS_REL];

/// `"<blob>@<commit>"` as stored in `SharedImport::blobs`.
fn stored_pair(imp: &ss::SharedImport, path: &str) -> Option<(String, Option<String>)> {
    let v = imp.blobs.get(path)?;
    Some(match v.split_once('@') {
        Some((b, c)) => (b.to_string(), Some(c.to_string()).filter(|c| !c.is_empty())),
        None => (v.clone(), None),
    })
}

fn store_pair(imp: &mut ss::SharedImport, path: &str, blob: &str, commit: &str) {
    imp.blobs
        .insert(path.to_string(), format!("{}@{}", blob, commit));
}

pub(super) fn blob_text(git: &GitBinary, root: &Path, sha: &str) -> Result<String, String> {
    Ok(String::from_utf8_lossy(&cat_blob(git, root, sha)?).into_owned())
}

/// Whose events a committed change causes (spec R14).
enum AuthorRule {
    /// One answer for everything (`None` = this install).
    Fixed(Option<String>),
    /// Per entity: the owner of the band its id lies in.
    ByBand,
}

struct Authors {
    me: String,
    structure: Option<ProjectStructure>,
}

impl Authors {
    /// The `SDH-Participant:` logins of the commits in `from..HEAD` that touched
    /// `path`. `None` when the range cannot be used (no recorded commit, or it
    /// is no longer an ancestor of HEAD).
    fn trailer_logins(
        git: &GitBinary,
        root: &Path,
        from: Option<&str>,
        head: &str,
        path: &str,
    ) -> Option<Vec<String>> {
        let from = from?;
        if !git_sync::is_ancestor(git, root, from, head).unwrap_or(false) {
            return None;
        }
        let out = spawn_cmd(&git.0)
            .args([
                "log",
                "--format=%(trailers:key=SDH-Participant,valueonly)",
                &format!("{from}..{head}"),
                "--",
                path,
            ])
            .current_dir(root)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| ss::is_valid_login(l))
                .map(String::from)
                .collect(),
        )
    }

    /// This install's own login does not count. Exactly one other distinct
    /// login -> that login; none -> `None`; several (or an unusable range) ->
    /// decided per entity by band.
    fn rule(&self, logins: Option<Vec<String>>) -> AuthorRule {
        let Some(logins) = logins else {
            return AuthorRule::ByBand;
        };
        let mut distinct: Vec<String> = Vec::new();
        for l in logins {
            if !ss::logins_equal(&l, &self.me) && !distinct.iter().any(|d| ss::logins_equal(d, &l))
            {
                distinct.push(l);
            }
        }
        match distinct.len() {
            0 => AuthorRule::Fixed(None),
            1 => AuthorRule::Fixed(distinct.pop()),
            _ => AuthorRule::ByBand,
        }
    }

    fn resolve(&self, rule: &AuthorRule, number: Option<i64>) -> Option<String> {
        match rule {
            AuthorRule::Fixed(a) => a.clone(),
            AuthorRule::ByBand => {
                let (s, n) = (self.structure.as_ref()?, number?);
                let owner = ss::band_owner(s, n);
                (!ss::logins_equal(&owner, &self.me)).then_some(owner)
            }
        }
    }
}

/// `T-500001` / `B-000042` -> the number.
fn id_number(id: &str) -> Option<i64> {
    id.split_once('-')?.1.parse().ok()
}

/// Import what arrived by commit into the local database (spec R11 step 1).
///
/// Called by phase A once the recipient branches have been fast-forwarded, for
/// every shared repo. For each of `todo.md`, `done.md` and `bug-reports.md`
/// whose blob in HEAD differs from the one this install last imported or
/// committed (`SharedImport::blobs`), the difference "stored -> HEAD" is applied
/// to the database as truth, protected fields and new rows included, with the
/// author of Р14. The bugs file is then reconciled against the work tree like
/// always, so an UNCOMMITTED local edit of a protected field is restored while a
/// committed one sticks.
///
/// The first sync (nothing stored yet) is the baseline: tasks apply nothing and
/// leave it to the ordinary disk run; bugs run the one-time migration when it
/// has not happened, otherwise only the rows that differ from what the database
/// renders are applied. A file that fails to import keeps its old stored blob,
/// so the next sync retries it.
/// Caller holds `specs_policy_guard(repo_id)` — `after_fetch` runs the import
/// inside the same hold as its freshness-gated branch section, so a repath
/// cannot slip between the generation check and the import's database and
/// work-tree writes (T-000243 review, fourteenth pass).
pub fn import_incoming(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    root: &Path,
) -> Result<(), String> {
    import_incoming_verified(db, git, repo_id, root, None)
}

fn import_incoming_verified(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    root: &Path,
    expected: Option<&str>,
) -> Result<(), String> {
    let Some(head) = git_sync::rev_parse(git, root, "HEAD")? else {
        return Ok(());
    };
    if expected.is_some_and(|tip| tip != head) {
        return Err("checkout changed before chronology import".into());
    }
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let structure = mirror_protocol(db, git, root, repo_id, Some(&head), &IMPORT_FILES)?;
    if (expected.is_some() || !cfg!(test)) && structure.is_none() {
        return Err(format!(
            "{PROTOCOL_PATH}: awaiting verified chronology in this checkout"
        ));
    }
    import_mirror_commit(
        db,
        git,
        &repo,
        root,
        &head,
        structure.as_ref(),
        &IMPORT_FILES,
    )
    .map(|_| ())
}

fn import_mirror_commit(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    head: &str,
    structure: Option<&ProjectStructure>,
    files: &[&str],
) -> Result<super::tasks::SyncTasksReport, String> {
    let repo_id = repo.id;
    let imp = ss::read_shared_import(db, repo_id);
    let active = structure.is_some();
    let authors = Authors {
        me: db.github_login().unwrap_or_default(),
        structure: if active {
            structure.cloned()
        } else {
            // Legacy fixture path only. Never use this for active attribution.
            repo.github_name.as_deref().and_then(|gh| {
                ss::read_structure_file(root, gh, &ss::AdminVerified::load(db))
                    .ok()
                    .flatten()
            })
        },
    };
    let mut clocks = BTreeMap::new();
    let mut head_blob: BTreeMap<&str, Option<String>> = BTreeMap::new();
    for &p in files {
        if active {
            let (oid, ledger) = pinned_mirror_file(git, root, head, p)?;
            head_blob.insert(p, oid);
            clocks.insert(p, ledger);
        } else {
            head_blob.insert(p, git_sync::blob_sha_at(git, root, head, p)?);
        }
    }
    let pending = |imp: &ss::SharedImport, p: &str| -> bool {
        match (&head_blob[p], stored_pair(imp, p)) {
            (Some(h), Some((s, _))) => *h != s,
            (Some(_), None) => true,
            (None, _) => false,
        }
    };
    let mut errors: Vec<String> = Vec::new();
    let mut done: Vec<&str> = Vec::new();
    let mut clock_changed = BTreeSet::new();
    if active {
        for &rel in files {
            if let Some((_, Some(prev))) = stored_pair(&imp, rel) {
                if prev == head {
                    continue;
                }
                if protocol_blob(git, root, &prev)?.is_none() {
                    clock_changed.insert(rel);
                    continue;
                }
                let locations = crate::sync::edit_clocks::ledger_locations(rel);
                for path in locations {
                    if git_sync::blob_sha_at(git, root, &prev, &path)?
                        != git_sync::blob_sha_at(git, root, head, &path)?
                    {
                        clock_changed.insert(rel);
                        break;
                    }
                }
            }
        }
    }
    let mut task_report = super::tasks::SyncTasksReport {
        imported: 0,
        events_emitted: 0,
    };

    // Tasks.
    if files.contains(&TODO_REL)
        && (pending(&imp, TODO_REL)
            || pending(&imp, DONE_REL)
            || clock_changed.contains(TODO_REL)
            || clock_changed.contains(DONE_REL))
    {
        let run = || {
            use crate::sync::edit_clocks::ClockLedger;
            let todo = clocks
                .get(TODO_REL)
                .cloned()
                .flatten()
                .unwrap_or_else(|| ClockLedger::new(TODO_REL));
            let done = clocks
                .get(DONE_REL)
                .cloned()
                .flatten()
                .unwrap_or_else(|| ClockLedger::new(DONE_REL));
            import_tasks(
                db,
                git,
                root,
                repo_id,
                &imp,
                head,
                &head_blob,
                &authors,
                active.then_some((&todo, &done)),
                &clock_changed,
            )
        };
        match run() {
            Ok(report) => {
                task_report = report;
                done.extend([TODO_REL, DONE_REL]);
            }
            Err(e) => errors.push(format!("tasks: {}", e)),
        }
    }
    // Bugs.
    if files.contains(&BUGS_REL) && (pending(&imp, BUGS_REL) || clock_changed.contains(BUGS_REL)) {
        match import_bugs(
            db,
            git,
            root,
            repo_id,
            &imp,
            head,
            &head_blob,
            &authors,
            active,
            clocks.get(BUGS_REL).and_then(Option::as_ref),
        ) {
            Ok(refused) => {
                done.push(BUGS_REL);
                if !refused.is_empty() {
                    errors.push(format!(
                        "bugs: {} row(s) with a value the schema refuses were not imported: {}",
                        refused.len(),
                        refused.join(", ")
                    ));
                }
            }
            Err(e) => {
                errors.push(format!("bugs: {}", e));
            }
        }
    }
    if !done.is_empty() {
        // Whole-JSON read-modify-write under the caller-held policy guard:
        // the fresh read and the write stay atomic vs lifecycle writers
        // (disable's marker, pin, disabling) — a stale snapshot must not
        // erase them (T-000243 review, eighth pass). Blob fields are not
        // lifecycle: no bump.
        let mut fresh = ss::read_shared_import(db, repo_id);
        for p in done {
            if let Some(Some(h)) = head_blob.get(p) {
                store_pair(&mut fresh, p, h, head);
            }
        }
        ss::write_shared_import(db, repo_id, &fresh)?;
    }

    // Active imports do not reconcile or regenerate the worktree. Phase B
    // must clock local edits before they can become database input.
    if !active
        && files.contains(&BUGS_REL)
        && errors.is_empty()
        && db
            .get_bugs_migrated_at(repo_id)
            .map_err(|e| e.to_string())?
            .is_some()
    {
        if let Err(e) = crate::sync::bugs::reconcile_bugs_for_snapshot(db, repo, None) {
            errors.push(format!("reconcile: {}", e));
        }
    }
    if errors.is_empty() {
        Ok(task_report)
    } else {
        Err(errors.join("; "))
    }
}

fn import_tasks(
    db: &AppDb,
    git: &GitBinary,
    root: &Path,
    repo_id: i64,
    imp: &ss::SharedImport,
    head_oid: &str,
    head_blob: &BTreeMap<&str, Option<String>>,
    authors: &Authors,
    clocks: Option<(
        &crate::sync::edit_clocks::ClockLedger,
        &crate::sync::edit_clocks::ClockLedger,
    )>,
    clock_changed: &BTreeSet<&str>,
) -> Result<super::tasks::SyncTasksReport, String> {
    let (st_todo, st_done) = (stored_pair(imp, TODO_REL), stored_pair(imp, DONE_REL));
    let migrated = db
        .get_tasks_migrated_at(repo_id)
        .map_err(|e| e.to_string())?
        .is_some();
    if !migrated || st_todo.is_none() && st_done.is_none() {
        if clocks.is_some() {
            let todo = head_blob[TODO_REL]
                .as_ref()
                .map(|oid| blob_text(git, root, oid))
                .transpose()?;
            let done = head_blob[DONE_REL]
                .as_ref()
                .map(|oid| blob_text(git, root, oid))
                .transpose()?;
            return crate::sync::tasks::sync_tasks_from_verified_contents(
                db,
                repo_id,
                todo.as_deref(),
                done.as_deref(),
                None,
                clocks,
            );
        }
        return Ok(super::tasks::SyncTasksReport {
            imported: 0,
            events_emitted: 0,
        });
    }
    let prev_text = |st: &Option<(String, Option<String>)>| -> Result<String, String> {
        match st {
            Some((b, _)) => blob_text(git, root, b).or_else(|_| Ok(String::new())),
            None => Ok(String::new()),
        }
    };
    let head_text = |p: &str| -> Result<Option<String>, String> {
        match &head_blob[p] {
            Some(b) => Ok(Some(blob_text(git, root, b)?)),
            None => Ok(None),
        }
    };
    let (prev_todo, prev_done) = (prev_text(&st_todo)?, prev_text(&st_done)?);
    let (head_todo, head_done) = (head_text(TODO_REL)?, head_text(DONE_REL)?);

    let mut logins: Option<Vec<String>> = Some(Vec::new());
    for (p, st) in [(TODO_REL, &st_todo), (DONE_REL, &st_done)] {
        let from = st.as_ref().and_then(|s| s.1.as_deref());
        let text_changed = head_blob[p].as_deref() != st.as_ref().map(|s| s.0.as_str());
        let mut paths = Vec::new();
        if text_changed {
            paths.push(p.to_owned());
        }
        if clock_changed.contains(p) {
            paths.extend(crate::sync::edit_clocks::ledger_locations(p));
        }
        for path in &paths {
            match (
                Authors::trailer_logins(git, root, from, head_oid, path),
                logins.as_mut(),
            ) {
                (Some(l), Some(all)) => all.extend(l),
                _ => logins = None,
            }
        }
    }
    let previous_ledger = |rel, pair: &Option<(String, Option<String>)>| {
        use crate::sync::edit_clocks::ClockLedger;
        let Some((_, Some(rev))) = pair else {
            return Ok(ClockLedger::new(rel));
        };
        if protocol_blob(git, root, rev)?.is_none() {
            return Ok(ClockLedger::new(rel));
        }
        Ok::<_, String>(
            committed_ledger(git, root, rev, rel, false)?.unwrap_or_else(|| ClockLedger::new(rel)),
        )
    };
    let previous = if clocks.is_some() {
        Some((
            previous_ledger(TODO_REL, &st_todo)?,
            previous_ledger(DONE_REL, &st_done)?,
        ))
    } else {
        None
    };
    let rule = authors.rule(logins);
    let author_of = |id: &str| authors.resolve(&rule, id_number(id));
    crate::sync::tasks::sync_tasks_incoming(
        db,
        repo_id,
        (&prev_todo, &prev_done),
        (head_todo.as_deref(), head_done.as_deref()),
        &author_of,
        clocks,
        previous.as_ref().map(|(todo, done)| (todo, done)),
    )
}

/// Import the bugs file; returns the ids of rows that were refused.
///
/// The first sync (nothing stored) of an already migrated repo applies the
/// database-render baseline only when the work-tree file equals HEAD's copy (a
/// clean tree: the database is merely stale). A file that differs holds local
/// work that is not committed yet, so HEAD is recorded as the baseline without
/// applying anything.
fn import_bugs(
    db: &AppDb,
    git: &GitBinary,
    root: &Path,
    repo_id: i64,
    imp: &ss::SharedImport,
    head_oid: &str,
    head_blob: &BTreeMap<&str, Option<String>>,
    authors: &Authors,
    active: bool,
    ledger: Option<&crate::sync::edit_clocks::ClockLedger>,
) -> Result<Vec<String>, String> {
    use crate::sync::bugs as bugs_sync;
    if db
        .get_bugs_migrated_at(repo_id)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        if active {
            let text = head_blob[BUGS_REL]
                .as_ref()
                .map(|oid| blob_text(git, root, oid))
                .transpose()?;
            bugs_sync::migrate_bugs_from_contents(db, repo_id, text.as_deref())?;
        } else {
            bugs_sync::migrate_bugs_for_repo(db, repo_id)?;
        }
        return Ok(Vec::new());
    }
    let Some(head_sha) = &head_blob[BUGS_REL] else {
        return Ok(Vec::new());
    };
    let stored = stored_pair(imp, BUGS_REL);
    let prev_text = match &stored {
        Some((b, _)) => blob_text(git, root, b).ok(),
        None => None,
    };
    let prev_text = match prev_text {
        Some(t) => t,
        None => {
            if !active {
                let on_disk = if root.join(BUGS_REL).is_file() {
                    hash_files(git, root, &[BUGS_REL.to_string()])?.remove(BUGS_REL)
                } else {
                    None
                };
                if on_disk.as_ref() != Some(head_sha) {
                    return Ok(Vec::new());
                }
            }
            // Baseline: what the database renders now, so only real differences apply.
            let notes: Vec<crate::models::FileBugNote> = db
                .list_bugs_for_md(repo_id)
                .map_err(|e| e.to_string())?
                .iter()
                .map(bugs_sync::bug_to_file_note)
                .collect();
            crate::export::generate_bug_reports(&notes)
        }
    };
    let head_text = blob_text(git, root, head_sha)?;
    let from = stored.as_ref().and_then(|s| s.1.as_deref());
    let rule = authors.rule(Authors::trailer_logins(git, root, from, head_oid, BUGS_REL));
    let author_of = |n: i64| authors.resolve(&rule, Some(n));
    let report = bugs_sync::import_bug_delta(db, repo_id, &prev_text, &head_text, &author_of)?;
    if let Some(ledger) = ledger {
        bugs_sync::apply_pinned_bug_tombstones(db, repo_id, &head_text, ledger)?;
    }
    Ok(report.refused)
}

/// Legacy worktree mirroring already saw this install's own edits. For active
/// chronology, leave them pending: only a verified commit import can advance
/// the DB checkpoint, even for this install's own commits.
/// A file whose stored blob is neither absent nor the blob it had before the
/// commit (`pre_head`) has a pending import and keeps its old record.
fn record_own_commit(
    db: &AppDb,
    git: &GitBinary,
    root: &Path,
    repo_id: i64,
    pre_head: Option<&str>,
) {
    let Ok(Some(head)) = git_sync::rev_parse(git, root, "HEAD") else {
        return;
    };
    if !matches!(protocol_blob(git, root, &head), Ok(None)) {
        return;
    }
    let mut imp = ss::read_shared_import(db, repo_id);
    let mut touched = false;
    for p in IMPORT_FILES {
        let Ok(Some(now)) = git_sync::blob_sha_at(git, root, &head, p) else {
            continue;
        };
        let before = pre_head
            .and_then(|h| git_sync::blob_sha_at(git, root, h, p).ok())
            .flatten();
        let ok = match stored_pair(&imp, p) {
            None => true,
            Some((s, _)) => s == now || Some(&s) == before.as_ref(),
        };
        if ok {
            store_pair(&mut imp, p, &now, &head);
            touched = true;
        }
    }
    if touched {
        let _ = ss::write_shared_import(db, repo_id, &imp);
    }
}

// ---------------------------------------------------------------------------
// Phase A
// ---------------------------------------------------------------------------

struct RepoPass {
    repo: Repository,
    root: PathBuf,
    login: String,
    /// `None` when the repo is not processed (untrusted structure, no login).
    role: Option<Role>,
    structure: Option<ProjectStructure>,
    /// T-000243 review (second pass): why `structure` is `None` when discovery
    /// REFUSED a copy (malformed / untrusted authoritative structure): the
    /// reason must survive to the render, which may not quietly re-read the
    /// work tree — its (possibly stale) policy is exactly what the refusal
    /// rejected. `None` here + `None` in `structure` = no structure anywhere
    /// (the legacy default-on).
    structure_refused: Option<String>,
    /// T-000243: the effective `docs/superpowers/` policy this pass settled on
    /// (phase A). Phase B resolves it again: a toggle between the phases must
    /// not leave the old `on` in the deferred half of the pass.
    share_specs: bool,
    own_branch: Option<String>,
    recipients: Vec<String>,
    notes: Vec<StatusNote>,
    /// Recurring non-status problems of this pass (reported when they change).
    issues: Vec<SyncIssue>,
    /// No fetch or push of this pass failed.
    net_ok: bool,
    /// `git fetch` really ran (and succeeded) in this pass.
    fetched: bool,
    force_push_slot: bool,
    /// Lower-cased non-current recipient branches that hold commits that are
    /// not ours: never plumbed into, never pushed.
    blocked: HashSet<String>,
    /// Do not plumb into a private branch; publish shared paths on origin's tip.
    detached_only: HashSet<String>,
    checked_merges: HashSet<String>,
    protocol_by_tip: HashMap<String, Option<String>>,
    owner_protocol: Option<(String, String)>, // canonical dev tip and its verified marker blob
    activation_residue: Option<activation_retry::Residue>,
    activation_hold: bool,
    require_chronology: bool,
    missing_published_dev: Option<String>,
    committed: bool,
    /// Rules whose canon this pass took from the owner (T-000224).
    canon_changed: Vec<String>,
    /// (repo, login) pairs whose trust rests on a GitHub administrator check the
    /// frontend has to make (T-000227).
    admin_checks: Vec<AdminCheck>,
    /// T-000243 review (third pass): phase B found the repo no longer in the
    /// state phase A captured (sharing switched off, or the cached role moved,
    /// between the phases) and cancelled the policy-sensitive half of the
    /// pass. `finish` then settles no status from it either — the writer that
    /// won the guard owns the repo's state now (e.g. a disable that left a
    /// `push_failed` status with its `disabling` marker must not have it
    /// cleared by a cancelled pass's empty notes).
    cancelled: bool,
    /// T-000243 review (sixth pass): the lifecycle generation sealed when
    /// this pass's phase-A decisions started (see `lifecycle_generation`).
    /// `None` only for passes built outside `run_phase_a` (tests): they
    /// settle unconditionally, as before.
    lifecycle_gen: Option<u64>,
    /// T-000243 review (seventh pass): lifecycle bumps THIS pass caused
    /// itself (role adoption, pin, disable-retry cleanup). `seal_lifecycle_gen`
    /// subtracts them: only a FOREIGN bump between the capture and the seal
    /// makes the pass stale.
    own_bumps: u32,
    /// T-000248: the merge driver registered successfully in this pass — a
    /// current-branch auto-merge is attempted only then: without the driver
    /// a shared file that changed on both sides conflicts textually.
    driver_ready: bool,
    /// T-000248: a merge attempt left the repo unverified — the rest of this
    /// pass must not mutate it: no import, no proposals, no canon, no phase
    /// B (like `cancelled`, but for a filesystem-trust failure, not a
    /// lifecycle one; the status stays untouched as well — the issue carries
    /// the reason).
    halt: bool,
    /// T-000260: lower-cased merge-target branches whose remote tip the stale
    /// gate refused. For a PUBLISH recipient phase B repairs the remote with
    /// a detached sync commit on its tip — never a force-push, never a merge
    /// of the stale content.
    stale_refused: HashSet<String>,
    /// T-000260: the stale gate evaluated the checked-out merge target this
    /// pass (every `Ok` of `ff_current` — including `Clean`, which means the
    /// remote is behind or clean). `settle_status` retains a persisted
    /// `RemoteFileStale` only while the gate has not run: an unevaluated
    /// pass must not clear a verdict it never checked.
    stale_checked: bool,
}

impl RepoPass {
    /// Ask the frontend to verify `login` as an administrator of `gh`, unless
    /// `login` is the owner segment of the repo (then nothing rests on the API).
    fn ask_admin_check(&mut self, gh: &str, login: &str) {
        if !ss::needs_admin_check(gh, login) {
            return;
        }
        let check = AdminCheck {
            repo: gh.to_string(),
            login: login.to_string(),
        };
        if !self.admin_checks.iter().any(|c| {
            c.repo.eq_ignore_ascii_case(&check.repo) && ss::logins_equal(&c.login, &check.login)
        }) {
            self.admin_checks.push(check);
        }
    }

    fn note(&mut self, status: SharedStatus, detail: impl Into<String>) {
        self.notes.push(StatusNote {
            status,
            detail: detail.into(),
            diverged: None,
            rejected_branch: None,
            ui: None,
        });
    }

    /// Seal under the guard: adopt the current generation only when every
    /// bump since `g0` is this pass's own lifecycle write (`own_bumps`) —
    /// a foreign bump (another sync's transition, a disable, an approval
    /// side effect) makes the pass stale. `g0` can never match again
    /// because generations are monotonic, so a rejected seal stays stale.
    fn seal_lifecycle_gen(&mut self, g0: u64) {
        let guard = specs_policy_guard(self.repo.id);
        let _g = guard.lock().unwrap();
        let cur = lifecycle_generation(self.repo.id, &self.root);
        self.lifecycle_gen = Some(if cur == g0 + u64::from(self.own_bumps) {
            cur
        } else {
            g0
        });
    }

    /// `Untrusted` with the reason of the structure check. A coded reason (a
    /// changed dev branch) goes to the UI as is and is spelled out for the issue.
    fn note_untrusted(&mut self, reason: String) {
        let coded = ss::parse_dev_branch_changed(&reason).is_some();
        self.notes.push(StatusNote {
            status: SharedStatus::Untrusted,
            detail: ss::humanize_untrusted_reason(&reason),
            diverged: None,
            rejected_branch: None,
            ui: coded.then_some(reason),
        });
    }

    /// `PushRejected` (protected branch) for `branch`.
    fn note_push_rejected(&mut self, branch: &str, message: String) {
        self.notes.push(StatusNote {
            status: SharedStatus::PushRejected,
            detail: message,
            diverged: None,
            rejected_branch: Some(branch.to_string()),
            ui: None,
        });
    }

    /// `RemoteFileStale` for `branch`: the remote tip restores content the
    /// shared timeline superseded. `diverged` stays `None` — the UI detail
    /// carries the branch and the refused paths, and nothing in it may arm
    /// the Merge action (T-000260).
    fn note_remote_stale(&mut self, branch: &str, paths: &[String]) {
        self.notes.push(StatusNote {
            status: SharedStatus::RemoteFileStale,
            detail: format!(
                "{}: remote holds superseded shared content in: {}",
                branch,
                paths.join(", ")
            ),
            diverged: None,
            rejected_branch: None,
            ui: Some(serde_json::json!({ "branch": branch, "paths": paths }).to_string()),
        });
    }

    /// `NeedsManualMerge` after the sync's own merge attempt hit real
    /// conflicts — the settled issue's detail names the files so the user
    /// sees WHAT conflicts, not only that it diverged (T-000248).
    fn note_conflict(
        &mut self,
        branch: &str,
        files: &[String],
        current: bool,
        worktree: Option<&Path>,
    ) {
        self.notes.push(StatusNote {
            status: SharedStatus::NeedsManualMerge,
            detail: format!("{branch}: conflict in: {}", files.join(", ")),
            diverged: Some((branch.to_string(), current)),
            rejected_branch: None,
            ui: Some(serde_json::json!({ "branch": branch, "current": current, "files": files, "worktree": worktree }).to_string()),
        });
    }

    fn issue(&mut self, issue: SyncIssue) {
        self.issues.push(issue);
    }

    fn is_blocked(&self, branch: &str) -> bool {
        self.blocked.contains(&branch.to_ascii_lowercase())
    }
}

/// The result of phase A, consumed by `finish`.
pub struct SharedSync {
    passes: Vec<RepoPass>,
    /// Repos the shared path took over: the ordinary auto-commit skips them.
    pub handled: HashSet<i64>,
    /// Rules whose canon changed because an owner's committed copy differs
    /// (T-000224): the project sync renders everywhere when this is not empty.
    pub canon_changed: Vec<String>,
    /// Every shared repo of this run whose structure names a main that is not
    /// the repo owner, with that main: the frontend verifies (or re-verifies)
    /// them against GitHub (T-000227). Covers both the structures refused for
    /// lack of a verification and those currently trusted through one.
    pub admin_checks: Vec<AdminCheck>,
}

impl SharedSync {
    pub fn empty() -> Self {
        SharedSync {
            passes: Vec::new(),
            handled: HashSet::new(),
            canon_changed: Vec::new(),
            admin_checks: Vec::new(),
        }
    }

    /// The trusted structure phase A settled for `repo_id`, if it did: what the
    /// CLAUDE.md section's shared block is written from (a pending helper has
    /// no structure file in the work tree yet).
    pub fn structure_of(&self, repo_id: i64) -> Option<&ProjectStructure> {
        self.passes
            .iter()
            .find(|p| p.repo.id == repo_id)
            .and_then(|p| p.structure.as_ref())
    }

    /// T-000243 review (second pass): phase A's structure outcome for
    /// `repo_id` as the TRI-STATE the policy needs. `Ok(None)` = no structure
    /// anywhere (or no pass for the repo — discovery was not refused, it just
    /// did not run): the legacy default applies, and `effective_share_specs`
    /// re-reads the work tree the same validated way. `Ok(Some(_))` = a
    /// structure phase A accepted. `Err(reason)` = discovery REFUSED a copy
    /// (malformed / untrusted authoritative structure): the caller must block
    /// the policy-sensitive operation and report the reason — re-reading the
    /// work tree would hand the policy to a stale copy the refusal just
    /// rejected. (The owner's own work-tree read error in `phase_a_main` is
    /// deliberately NOT a refusal: the owner's policy is its own database
    /// row, which stays readable, and its phase B never runs with a broken
    /// file.)
    ///
    /// T-000243 review (third pass): for a repo WITHOUT a pass the `Ok(None)`
    /// arm no longer means "authoritatively absent" — phase A is
    /// project-scoped and never ran for the repo. A RENDER (the only consumer
    /// that must answer for a repo it did not discover) resolves its policy
    /// through `render_state_of` instead, which performs the discovery
    /// itself.
    pub fn structure_state_of(&self, repo_id: i64) -> Result<Option<&ProjectStructure>, String> {
        match self.passes.iter().find(|p| p.repo.id == repo_id) {
            Some(p) => match &p.structure_refused {
                Some(reason) => Err(reason.clone()),
                None => Ok(p.structure.as_ref()),
            },
            None => Ok(None),
        }
    }

    /// Did phase A produce a pass for `repo_id` in this SharedSync? `false`
    /// means discovery never ran for the repo HERE — phase A is
    /// project-scoped, and a KNOWN shared repo of another project (the server
    /// repo of a connected microservice, which this project's sync renders)
    /// gets no pass — NOT that no structure exists authoritatively.
    pub fn has_pass(&self, repo_id: i64) -> bool {
        self.passes.iter().any(|p| p.repo.id == repo_id)
    }

    /// T-000243 review (third pass): the structure state a RENDER (the managed
    /// `.gitignore` of the project sync) resolves a shared repo's policy from,
    /// distinguishing "phase A discovered this repo" from "phase A never ran
    /// for it". T-000243 review (fourth pass): a HELPER's answer is ALWAYS
    /// fresh authoritative discovery (`render_structure_opt`) — a phase-A
    /// snapshot may already be superseded by another SharedSync of this
    /// install that fetched and accepted a newer structure between the
    /// phases, and the work tree alone may hold the stale copy. Only the
    /// OWNER side still answers from its pass (its policy is its own
    /// database row anyway, so the structure matters little) or `None`.
    pub fn render_state_of(
        &self,
        db: &AppDb,
        git: Option<&GitBinary>,
        repo: &Repository,
    ) -> Result<Option<ProjectStructure>, String> {
        if policy_is_local(db, repo) {
            return match self.has_pass(repo.id) {
                // A pass of THIS sync answers with its phase-A outcome, so a
                // refusal stays a refusal.
                true => self.structure_state_of(repo.id).map(|s| s.cloned()),
                false => Ok(None),
            };
        }
        render_structure_opt(db, git, repo)
    }
}

// ----- throttles ------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum NetKind {
    Fetch,
    Push,
}

/// Minimum time between two fetches (and between two pushes) of one repo, so
/// two project syncs in the same tick do not redo the network work.
fn min_net_interval() -> Duration {
    if cfg!(test) {
        Duration::ZERO
    } else {
        Duration::from_secs(30)
    }
}

/// True (and the slot is taken) when `interval` has passed since the last slot
/// of this kind for this repo.
fn net_slot(kind: NetKind, repo_id: i64, root: &Path, interval: Duration) -> bool {
    static LAST: OnceLock<Mutex<HashMap<(NetKind, i64, String), Instant>>> = OnceLock::new();
    let map = LAST.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (kind, repo_id, root.to_string_lossy().into_owned());
    let mut m = map.lock().unwrap();
    let now = Instant::now();
    match m.get(&key) {
        Some(t) if now.duration_since(*t) < interval => false,
        _ => {
            m.insert(key, now);
            true
        }
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Is a role-less foreign repo due for a probe? Takes the slot (persisted in
/// `SharedImport`) when it is. `root`/`expected` are the caller's captured
/// binding and generation: a repathed pass must not consume the NEW
/// checkout's probe slot for a probe it will not finish (T-000243 review,
/// seventeenth pass).
fn probe_due(db: &AppDb, repo_id: i64, root: &Path, expected: u64, now: i64) -> bool {
    // Whole-JSON read-modify-write: hold the guard so a concurrent lifecycle
    // writer (pin, disabling marker) cannot be clobbered by this snapshot.
    let guard = specs_policy_guard(repo_id);
    let _g = guard.lock().unwrap();
    if !lifecycle_is_current(repo_id, root, expected) {
        return false;
    }
    take_probe_slot(db, repo_id, now)
}

fn probe_interval_elapsed(imp: &ss::SharedImport, now: i64) -> bool {
    imp.last_probe_unix
        .is_none_or(|t| now - t >= PROBE_INTERVAL.as_secs() as i64)
}

/// Caller holds the repo guard and has checked the checkout generation.
fn take_probe_slot(db: &AppDb, repo_id: i64, now: i64) -> bool {
    let mut imp = ss::read_shared_import(db, repo_id);
    if !probe_interval_elapsed(&imp, now) {
        return false;
    }
    imp.last_probe_unix = Some(now);
    ss::write_shared_import(db, repo_id, &imp).is_ok()
}

// ----- recurring issues ---------------------------------------------------------

fn fingerprint(i: &SyncIssue) -> String {
    format!(
        "{:?}|{}|{}",
        i.code,
        i.target.as_deref().unwrap_or(""),
        i.detail.as_deref().unwrap_or("")
    )
}

/// The issues of this pass that were not already reported by the previous pass
/// of the same repo: a problem that keeps recurring is shown once.
fn fresh_issues(repo_id: i64, root: &Path, issues: Vec<SyncIssue>) -> Vec<SyncIssue> {
    static SEEN: OnceLock<Mutex<HashMap<(i64, String), HashSet<String>>>> = OnceLock::new();
    let map = SEEN.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (repo_id, root.to_string_lossy().into_owned());
    let current: HashSet<String> = issues.iter().map(fingerprint).collect();
    let previous = map.lock().unwrap().insert(key, current).unwrap_or_default();
    issues
        .into_iter()
        .filter(|i| !previous.contains(&fingerprint(i)))
        .collect()
}

fn repo_issue(code: Code, repo: &Repository) -> SyncIssue {
    SyncIssue::new(code, repo.display_name())
}

/// T-000266: degraded clocked resolutions surface as sync issues — one per
/// diagnostic, the file it concerns as the target. The strings arrive as
/// `"<path>: <text>"` (the planners prefix every diagnostic with its file);
/// a string without the prefix still surfaces, with the file left unnamed.
fn report_clock_diags(pass: &mut RepoPass, diags: Vec<String>) {
    for d in diags {
        if let Some(issue) = mirror_issue(&pass.repo, &d) {
            pass.issue(issue);
            continue;
        }
        let (file, text) = match d.split_once(": ") {
            Some((f, t)) if f.starts_with("docs/") || f.contains(".sdh/") => {
                (Some(f.to_string()), t.to_string())
            }
            _ => (None, d.clone()),
        };
        let mut issue = repo_issue(Code::SharedClockDegraded, &pass.repo).detail(text);
        issue.target = file;
        pass.issue(issue);
    }
}

// ----- safety guards ----------------------------------------------------------------

/// The repo may be touched: no merge or rebase in progress, HEAD on a branch,
/// no unmerged paths.
fn repo_ready(git: &GitBinary, root: &Path) -> bool {
    if !matches!(
        git_sync::repo_state(git, root),
        Ok(crate::git_ops::RepoState::Clean)
    ) {
        return false;
    }
    if !matches!(current_branch(git, root), Ok(Some(_))) {
        return false;
    }
    match spawn_cmd(&git.0)
        .args(["ls-files", "-u"])
        .current_dir(root)
        .output()
    {
        Ok(o) => o.status.success() && o.stdout.is_empty(),
        Err(_) => false,
    }
}

fn path_in_specs(file: &str, specs: &[String]) -> bool {
    specs
        .iter()
        .any(|s| file == s || file.starts_with(&format!("{}/", s)))
}

/// Are all commits of `branch` that origin does not have commits this app made?
/// Each must be authored by the SDH identity, have exactly one parent, carry the
/// exact sync subject and an `SDH-Participant:` trailer, and touch shared files
/// only. `true` when there are none.
fn local_only_commits_are_ours(git: &GitBinary, root: &Path, branch: &str) -> Result<bool, String> {
    Ok(local_tip_if_ours(git, root, branch)?.is_some())
}

/// `local_only_commits_are_ours`, answering with the tip it judged: `Some(sha)`
/// when every local-only commit up to that sha is ours. The judgement is of the
/// sha, not of the ref, so a caller that moves the branch can use the sha as the
/// compare-and-swap old value.
fn local_tip_if_ours(git: &GitBinary, root: &Path, branch: &str) -> Result<Option<String>, String> {
    let tip = git_sync::rev_parse(git, root, &local_ref(branch))?
        .ok_or_else(|| format!("branch '{}' does not exist", branch))?;
    let remote = git_sync::rev_parse(git, root, &remote_ref(branch))?;
    Ok(commits_are_ours(git, root, &tip, remote.as_deref(), false, false)?.then_some(tip))
}

const TRANSPORT_MERGE_SUBJECT: &str = "chore(sdh-sync): merge transport histories";

fn commits_are_ours(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    remote: Option<&str>,
    allow_transport_merge: bool,
    allow_owner_protocol: bool,
) -> Result<bool, String> {
    Ok(classify_local_commits(
        git,
        root,
        tip,
        remote,
        allow_transport_merge,
        allow_owner_protocol,
        false,
    )?
    .is_ours())
}

enum LocalCommits {
    Foreign,
    Owned,
    IncludesParkedJoin(ParkedJoin),
}

impl LocalCommits {
    fn is_ours(&self) -> bool {
        !matches!(self, Self::Foreign)
    }
}

#[derive(Default)]
struct ParkedJoin {
    // Keep every possible introduction after the first parked join. A
    // later join neither introduces a stamp nor discards earlier evidence.
    primaries: Vec<PrimaryCandidate>,
}

struct PrimaryCandidate {
    tip: String,
    parent: String,
    participant: String,
    paths: Vec<String>,
}

impl PrimaryCandidate {
    fn introductions(
        &self,
        git: &GitBinary,
        root: &Path,
        path: &str,
        binding: &str,
    ) -> Result<edit_clocks::ClockLedger, String> {
        let before = git_sync::show_file(git, root, &self.parent, path)?;
        let after = git_sync::show_file(git, root, &self.tip, path)?;
        let mut delta = crate::sync::clock_stamp::committed_edit_delta(
            path,
            before.as_deref(),
            after.as_deref(),
            (b"", b""),
            0,
        )?;
        let source = committed_ledger(git, root, &self.tip, path, false)?;
        let previous = committed_ledger(git, root, &self.parent, path, false)?;
        delta.entries.retain(|field, value| {
            let Some(entry) = source.as_ref().and_then(|ledger| ledger.get(field)) else {
                return false;
            };
            if entry.src != binding
                || value.h != entry.h
                || value.del != entry.del
                || previous.as_ref().and_then(|ledger| ledger.get(field)) == Some(entry)
            {
                return false;
            }
            value.clone_from(entry);
            true
        });
        Ok(delta)
    }
}

fn same_commit_tree(git: &GitBinary, root: &Path, a: &str, b: &str) -> Result<bool, String> {
    let trees = git_bytes(
        git,
        root,
        &[
            "rev-parse",
            &format!("{a}^{{tree}}"),
            &format!("{b}^{{tree}}"),
        ],
        &[],
    )?;
    let trees = std::str::from_utf8(&trees).map_err(|e| e.to_string())?;
    let mut trees = trees.lines();
    Ok(trees.next().zip(trees.next()).is_some_and(|(a, b)| a == b))
}

fn classify_local_commits(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    remote: Option<&str>,
    allow_transport_merge: bool,
    allow_owner_protocol: bool,
    classify_parked: bool,
) -> Result<LocalCommits, String> {
    let mut args: Vec<String> = vec!["rev-list".into(), "--topo-order".into(), "--reverse".into()];
    if let Some(remote) = remote {
        args.push(format!("{}..{}", remote, tip));
    } else {
        args.push(tip.to_string());
        args.push("--not".into());
        args.push(format!("--remotes={}", REMOTE));
    }
    let out = spawn_cmd(&git.0)
        .args(&args)
        .current_dir(root)
        .output()
        .map_err(|e| format!("git rev-list failed to start: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "git rev-list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // T-000243: this is the HISTORICAL allow-list of SDH paths, not the set of
    // files the current flag sends: a sync commit made while specs were shared
    // is still ours after the owner opts out (off stops future commits only),
    // so the specs path is always allowed here.
    let specs = sdh_commit_paths(Role::Main, "", true);
    let mut history = LocalCommits::Owned;
    for commit in String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        let shown = spawn_cmd(&git.0)
            .args(["show", "-s", "--format=%an%n%ae%n%P%n%s%n%b", commit])
            .current_dir(root)
            .output()
            .map_err(|e| format!("git show failed to start: {}", e))?;
        if !shown.status.success() {
            return Err(format!(
                "git show failed: {}",
                String::from_utf8_lossy(&shown.stderr).trim()
            ));
        }
        let text = String::from_utf8_lossy(&shown.stdout).into_owned();
        let mut lines = text.lines();
        let (name, email, parents, subject) = (
            lines.next().unwrap_or(""),
            lines.next().unwrap_or(""),
            lines.next().unwrap_or(""),
            lines.next().unwrap_or(""),
        );
        let mut participants = lines.filter_map(|l| l.strip_prefix("SDH-Participant:"));
        let participant = participants.next().map(str::trim);
        if name != SDH_COMMIT_NAME || email != SDH_COMMIT_EMAIL || participant.is_none() {
            return Ok(LocalCommits::Foreign);
        }
        let parents = parents.split_whitespace().collect::<Vec<_>>();
        let baseline = match parents.as_slice() {
            [p] if matches!(
                subject,
                "chore(sdh-sync): sync shared files"
                    | REMOVAL_SUBJECT
                    | PROPOSAL_SUBJECT
                    | DECISION_SUBJECT
                    | ACTIVATION_SUBJECT
                    | HISTORY_REPAIR_SUBJECT
                    | req_lanes::SUBJECT
                    | edit_history::COMPACT_SUBJECT
                    | edit_history::COMPACT_RECOVERY_SUBJECT
            ) =>
            {
                *p
            }
            [_, p] if subject == TRANSPORT_MERGE_SUBJECT && allow_transport_merge => {
                // The second parent must already belong to the destination.
                // rev-list above checks every unpublished first-parent commit
                // too; a trailer alone never authorizes private ancestry.
                let Some(remote) = remote else {
                    return Ok(LocalCommits::Foreign);
                };
                if !git_sync::is_ancestor(git, root, p, remote)? {
                    return Ok(LocalCommits::Foreign);
                }
                *p
            }
            _ => return Ok(LocalCommits::Foreign),
        };
        let files = git_bytes(
            git,
            root,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                "-z",
                "--no-renames",
                baseline,
                commit,
            ],
            &[],
        )?;
        let paths = split_nul(&files);
        if subject == req_lanes::SUBJECT {
            if !req_lanes::transport_delta(git, root, commit, &paths)? {
                return Ok(LocalCommits::Foreign);
            }
        } else {
            for path in &paths {
                if path == PROTOCOL_PATH && !allow_owner_protocol {
                    return Ok(LocalCommits::Foreign);
                }
                if req_lanes::in_docs(path) {
                    let [first, _] = parents.as_slice() else {
                        return Ok(LocalCommits::Foreign);
                    };
                    if !req_lanes::inherited_transport_pair(git, root, commit, first, path)? {
                        return Ok(LocalCommits::Foreign);
                    }
                } else if !path_in_specs(path, &specs) {
                    return Ok(LocalCommits::Foreign);
                }
            }
        }
        if classify_parked
            && matches!(history, LocalCommits::Owned)
            && parents.len() == 2
            && files.is_empty()
            && protocol_blob(git, root, baseline)?.is_some()
            && same_commit_tree(git, root, commit, baseline)?
        {
            // Compared against the validated second parent by oid, even if
            // the current fetched tip is a descendant of that parent.
            history = LocalCommits::IncludesParkedJoin(ParkedJoin::default());
        }
        if parents.len() == 1 && subject == "chore(sdh-sync): sync shared files" {
            if let LocalCommits::IncludesParkedJoin(parked) = &mut history {
                parked.primaries.push(PrimaryCandidate {
                    tip: commit.into(),
                    parent: baseline.into(),
                    participant: participant
                        .filter(|_| participants.next().is_none())
                        .unwrap_or("")
                        .into(),
                    paths,
                });
            }
        }
    }
    Ok(history)
}

// ----- phase A ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum FetchMode {
    /// A repo known to be shared: a failed fetch is a status.
    Always,
    /// Not known to be shared: a failed fetch is silent.
    Probe,
}

/// Phase A for the shared repos of `project_id` and a throttled probe of the
/// role-less foreign repos of the portfolio. `git` `None` (no git on this
/// machine) yields an empty pass.
pub fn run_phase_a(db: &AppDb, git: Option<&GitBinary>, project_id: Option<i64>) -> SharedSync {
    #[cfg(test)]
    let require_chronology = maintenance::FIXTURE_WRITER_VERSION.with(|v| v.borrow().is_some());
    #[cfg(not(test))]
    let require_chronology = true;
    run_phase_a_with(db, git, project_id, false, require_chronology)
}

#[cfg(test)]
pub(super) fn run_phase_a_with_chronology(
    db: &AppDb,
    git: &GitBinary,
    project_id: i64,
) -> SharedSync {
    run_phase_a_with(db, Some(git), Some(project_id), false, true)
}

/// Phase A for the role-less foreign repos only (no project in scope), the probe
/// of the sidebar "Sync" button. The user pressed the button on purpose, so the
/// 10-minute probe throttle is bypassed (the slot is still taken, so the
/// automatic probe of a project sync does not repeat it right away).
pub fn probe_role_less(db: &AppDb, git: Option<&GitBinary>) -> SharedSync {
    run_phase_a_with(db, git, None, true, !cfg!(test))
}

fn run_phase_a_with(
    db: &AppDb,
    git: Option<&GitBinary>,
    project_id: Option<i64>,
    force_probe: bool,
    require_chronology: bool,
) -> SharedSync {
    let mut sync = SharedSync::empty();
    let Some(git) = git else {
        return sync;
    };
    let repos = match db.list_all_repos() {
        Ok(r) => r,
        Err(_) => return sync,
    };
    let login = db.github_login();
    let now = unix_now();
    for mut repo in repos {
        let Some(gh) = repo.github_name.clone() else {
            continue;
        };
        let Some(lp) = repo.local_path.clone() else {
            continue;
        };
        let mut root = PathBuf::from(&lp);
        if !is_git_repo(&root) {
            continue;
        }
        // T-000243 review (sixth pass): the lifecycle generation is read
        // BEFORE this repo's shared-state read and every pass decision —
        // any lifecycle writer that bumps it afterwards (under the per-repo
        // guard, whenever it completes) makes this pass stale at `finish`,
        // no matter when or where its seal happens.
        // T-000243 review (eighth pass): the binding is RE-READ under the
        // same guard hold as the capture — `set_repo_local_path` serializes
        // against this, so a pass never captures a post-repath generation
        // for a pre-repath path (or the reverse).
        let guard = specs_policy_guard(repo.id);
        let mut lifecycle_gen = {
            let _g = guard.lock().unwrap();
            match db.get_repository(repo.id).ok().and_then(|r| r.local_path) {
                // Unconditional: `Path` equality normalizes separators and
                // `.` components while the generation key is the LITERAL
                // string — an "equivalent" spelling would capture the wrong
                // key's generation (T-000243 review, ninth pass).
                Some(p) => {
                    root = PathBuf::from(&p);
                    repo.local_path = Some(p);
                }
                None => {
                    // The binding was cleared meanwhile: nothing to sync.
                    continue;
                }
            }
            lifecycle_generation(repo.id, &root)
        };
        drop(guard);
        if !is_git_repo(&root) {
            continue;
        }
        let Ok(state) = db.get_shared_state(repo.id) else {
            continue;
        };
        let in_project = project_id.is_some() && repo.project_id == project_id;
        let owned_by_me = login.as_deref().is_some_and(|l| ss::repo_owner_is(&gh, l));

        if state.shared_mode {
            if !in_project {
                continue;
            }
            let Some(login) = login.as_deref() else {
                // Shared mode on, but this install does not know its login.
                let mut pass = new_pass(&repo, &root, "");
                pass.note(SharedStatus::NoLogin, "");
                pass.seal_lifecycle_gen(lifecycle_gen);
                sync.handled.insert(repo.id);
                sync.passes.push(pass);
                continue;
            };
            sync.handled.insert(repo.id);
            let mut pass = phase_a_main(
                db,
                git,
                &repo,
                &root,
                login,
                lifecycle_gen,
                false,
                require_chronology,
            );
            pass.seal_lifecycle_gen(lifecycle_gen);
            sync.passes.push(pass);
            continue;
        }
        if ss::read_shared_import(db, repo.id).disabling.is_some() {
            // Switched off, but the deletion of `.sdh/` did not reach the remote.
            if let Some(mut pass) = retry_disabling(db, git, &repo, &root, lifecycle_gen) {
                pass.seal_lifecycle_gen(lifecycle_gen);
                sync.passes.push(pass);
            }
            continue;
        }
        if state.shared_role.as_deref() == Some("main") {
            // Stale cache: the owner switched sharing off. ONE freshness-
            // checked transition — an obsolete observation cannot erase a
            // lifecycle that landed after this repo's generation capture.
            foreign_state_cleanup(db, repo.id, &root, lifecycle_gen);
            continue;
        }
        let Some(login) = login.as_deref() else {
            continue;
        };
        if owned_by_me {
            continue;
        }
        let known = state.shared_role.is_some();
        if known && !in_project {
            continue;
        }
        // A repo that was shared and is not any more may still have a clean-up to
        // finish (the contributor's own branch still tracks `.sdh/`): that is read
        // from facts and retried on every sync, not on the probe's schedule.
        if !known
            && in_project
            && ss::read_shared_import(db, repo.id)
                .pinned_dev_branch
                .is_some()
        {
            let mut pass = new_pass(&repo, &root, login);
            fetch_into(git, &mut pass, FetchMode::Probe);
            // The cleanup's own pin-clear bumps the generation; the pass
            // below must capture the RESULT, not the input — otherwise it
            // seals itself stale for a transition it did not make
            // (T-000243 review, sixteenth pass).
            lifecycle_gen +=
                drop_stale_structure(db, git, &repo, &root, pass.net_ok, lifecycle_gen);
        }
        // A role-less repo is probed at most every 10 minutes (persisted); one
        // that was refused as untrusted is looked at again on every sync.
        if !known && state.shared_status.is_none() {
            let due = probe_due(db, repo.id, &root, lifecycle_gen, now);
            if !due && !force_probe {
                continue;
            }
        }
        let mode = if known {
            FetchMode::Always
        } else {
            FetchMode::Probe
        };
        if let Some(mut pass) = phase_a_foreign(
            db,
            git,
            &repo,
            &root,
            &gh,
            login,
            mode,
            lifecycle_gen,
            require_chronology,
        ) {
            sync.handled.insert(repo.id);
            for rule in &pass.canon_changed {
                if !sync.canon_changed.contains(rule) {
                    sync.canon_changed.push(rule.clone());
                }
            }
            pass.seal_lifecycle_gen(lifecycle_gen);
            sync.passes.push(pass);
        }
    }
    for pass in &sync.passes {
        for c in &pass.admin_checks {
            if !sync.admin_checks.contains(c) {
                sync.admin_checks.push(c.clone());
            }
        }
    }
    sync
}

fn new_pass(repo: &Repository, root: &Path, login: &str) -> RepoPass {
    RepoPass {
        repo: repo.clone(),
        root: root.to_path_buf(),
        login: login.to_string(),
        role: None,
        structure: None,
        structure_refused: None,
        share_specs: true,
        own_branch: None,
        recipients: Vec::new(),
        notes: Vec::new(),
        issues: Vec::new(),
        net_ok: true,
        fetched: false,
        force_push_slot: false,
        blocked: HashSet::new(),
        detached_only: HashSet::new(),
        checked_merges: HashSet::new(),
        protocol_by_tip: HashMap::new(),
        owner_protocol: None,
        activation_residue: None,
        activation_hold: false,
        require_chronology: false,
        missing_published_dev: None,
        committed: false,
        canon_changed: Vec::new(),
        admin_checks: Vec::new(),
        cancelled: false,
        lifecycle_gen: None,
        own_bumps: 0,
        driver_ready: false,
        halt: false,
        stale_refused: HashSet::new(),
        stale_checked: false,
    }
}

/// `git fetch origin`, unless this repo was fetched less than 30 s ago.
fn fetch_into(git: &GitBinary, pass: &mut RepoPass, mode: FetchMode) {
    if !net_slot(NetKind::Fetch, pass.repo.id, &pass.root, min_net_interval()) {
        return;
    }
    let guard = specs_policy_guard(pass.repo.id);
    let _hold = guard.lock().unwrap();
    match git_sync::fetch_shared_heads(git, &pass.root) {
        Ok(()) => pass.fetched = true,
        Err(e) => {
            pass.net_ok = false;
            if mode == FetchMode::Always {
                pass.note(SharedStatus::FetchFailed, e.to_string());
            }
        }
    }
}

/// Run the same checked shared pass for one owner repository, independently
/// of the portfolio timer. The caller retries only transient network failures.
pub(crate) fn deliver_rule_proposals(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    branch: &str,
    require_chronology: bool,
) -> Result<bool, String> {
    let generation = lifecycle_generation(repo.id, root);
    let account = super::topology::remote_req::rule_proposal_account(db);
    let origin = git_sync::rev_parse(git, root, &remote_ref(branch))?;
    let Some(verified) = verified_rule_owner(db, git, repo, root, branch, origin.as_deref()) else {
        return Ok(false);
    };
    // The queue keys identities case-insensitively; the shared pass must
    // preserve the spelling the normal project sync writes to the structure.
    let Some(login) = db
        .github_login()
        .filter(|login| ss::logins_equal(login, &verified))
    else {
        return Ok(false);
    };
    let guard = specs_policy_guard(repo.id);
    let fetched = {
        let _hold = guard.lock().unwrap();
        if !lifecycle_is_current(repo.id, root, generation)
            || account != super::topology::remote_req::rule_proposal_account(db)
        {
            return Ok(false);
        }
        git_sync::fetch_shared_heads(git, root)
    };
    match fetched {
        Ok(()) => {}
        Err(e)
            if matches!(
                e.kind,
                git_sync::NetErrorKind::Network | git_sync::NetErrorKind::Timeout
            ) =>
        {
            return Ok(true);
        }
        Err(e) => {
            if e.kind == git_sync::NetErrorKind::Auth {
                let _ = db.block_pending_rule_acceptances(repo.id);
            }
            return Err(e.to_string());
        }
    }
    if account != super::topology::remote_req::rule_proposal_account(db)
        || !lifecycle_is_current(repo.id, root, generation)
    {
        return Ok(false);
    }
    let mut pass = phase_a_main(
        db,
        git,
        repo,
        root,
        &login,
        generation,
        true,
        require_chronology,
    );
    let still_pending = || {
        db.list_rule_acceptances(repo.id)
            .map(|rows| {
                rows.iter().any(|row| {
                    use crate::models::{acceptance_pub_state as ps, acceptance_status as s};
                    row.pub_state == ps::PENDING
                        && matches!(
                            row.status.as_str(),
                            s::PREPARED | s::DECIDED | s::APPLIED | s::RENDERED
                        )
                })
            })
            .map_err(|e| e.to_string())
    };
    if pass.halt
        && pass.issues.iter().any(|issue| {
            issue.code == Code::SharedChronologyDeferred
                && issue
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.starts_with(MIRROR_WAIT))
        })
    {
        // The normal pass requires a checkout that already carries the proved
        // marker. Let maintenance adopt it, then retry the durable decision.
        if !still_pending()? {
            return Ok(false);
        }
        if let Some(attempt) = maintenance::ChronologyAttempt::for_repo(repo, true) {
            if lifecycle_is_current(repo.id, root, generation)
                && account == super::topology::remote_req::rule_proposal_account(db)
            {
                maintenance::run_chronology_attempt(db, git, attempt);
            }
        }
        return Ok(true);
    }
    pass.seal_lifecycle_gen(generation);
    let mut sync = SharedSync::empty();
    sync.passes.push(pass);
    let result = sync.finish_with_activation(db, Some(git), false);
    let publish = sweep_rule_publications(db, git, repo, root, branch);
    for issue in &result.issues {
        eprintln!(
            "[rule-proposals] repo {}: {}",
            repo.id,
            issue.detail.as_deref().unwrap_or("shared delivery issue")
        );
    }
    if !publish.is_empty() {
        eprintln!("[rule-proposals] repo {}: {}", repo.id, publish.join("; "));
    }
    if result.retry_rule_delivery {
        still_pending()
    } else {
        Ok(false)
    }
}

fn own_branch_of(db: &AppDb, repo_id: i64) -> Option<String> {
    db.get_autocommit_branch(repo_id)
        .ok()
        .flatten()
        .map(|b| b.trim().to_string())
        .filter(|b| ss::is_valid_branch_name(b))
}

fn phase_a_main(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    login: &str,
    gen0: u64,
    prefetched: bool,
    require_chronology: bool,
) -> RepoPass {
    let mut pass = new_pass(repo, root, login);
    pass.require_chronology = require_chronology;
    let gh = repo.github_name.clone().unwrap_or_default();
    pass.role = Some(Role::Main);
    pass_role_transition(&mut pass, db, Some("main"), gen0);
    let expected = gen0 + u64::from(pass.own_bumps);
    register_driver(git, &mut pass, expected);
    let owner_branch = own_branch_of(db, repo.id);
    if let Some(branch) = &owner_branch {
        if let Err(e) = remember_published_owner_branch(db, git, repo.id, root, branch, expected) {
            pass.note(SharedStatus::FetchFailed, e);
            return pass;
        }
    }
    if prefetched {
        pass.fetched = true;
        pass.force_push_slot = true;
    } else {
        fetch_into(git, &mut pass, FetchMode::Always);
    }
    let admins = ss::AdminVerified::load(db);
    // The main's own trust may rest on an administrator verification (an
    // organization's repo): ask the frontend to (re)verify this login on every
    // sync, so a revoked admin is noticed.
    pass.ask_admin_check(&gh, login);
    if require_chronology && pass.fetched {
        if let Some(branch) = owner_branch.as_deref() {
            let guard = specs_policy_guard(repo.id);
            let _hold = guard.lock().unwrap();
            if lifecycle_is_current(repo.id, root, expected) {
                let topology = (|| {
                    maintenance::verify_bound_origin(git, root, &gh)?;
                    let Some(tip) = git_sync::rev_parse(git, root, &remote_ref(branch))? else {
                        return Ok(());
                    };
                    if git_sync::blob_sha_at(git, root, &tip, STRUCTURE_REL_PATH)?.is_none() {
                        // A new shared setup is bootstrapped by maintenance.
                        return Ok(());
                    }
                    let mut attempted = false;
                    let result = super::topology::maintain_owner(
                        db,
                        git,
                        repo,
                        root,
                        login,
                        branch,
                        &tip,
                        |paths| {
                            attempted = true;
                            maintenance::verify_bound_origin(git, root, &gh)?;
                            maintenance::publish(git, root, login, branch, &tip, paths)
                        },
                    );
                    if attempted {
                        git_sync::fetch_shared_heads(git, root).map_err(|e| e.to_string())?;
                    }
                    result.map(|_| ())
                })();
                if let Err(e) = topology {
                    pass.issue(
                        repo_issue(Code::ManagedFileFailed, repo)
                            .target(super::topology::PATH)
                            .detail(e),
                    );
                }
            }
        }
    }
    match ss::read_structure_file(root, &gh, &admins) {
        Ok(s) => pass.structure = s,
        Err(reason) => {
            pass.note_untrusted(reason);
            pass.role = None;
            return pass;
        }
    }
    if let Some(dev) = pass.structure.as_ref().map(|s| s.main.dev_branch.clone()) {
        let missing = (|| {
            let was_published = ss::read_shared_import(db, repo.id)
                .published_owner_branch
                .is_some_and(|b| same_branch(&b, &dev));
            Ok::<_, String>(
                git_sync::rev_parse(git, root, &remote_ref(&dev))?.is_none()
                    && (was_published
                        || match git_sync::rev_parse(git, root, &local_ref(&dev))? {
                            Some(local) => protocol_blob(git, root, &local)?.is_some(),
                            None => false,
                        }),
            )
        })();
        match missing {
            Ok(true) => {
                pass.missing_published_dev = Some(dev.clone());
                pass.note(
                    SharedStatus::FetchFailed,
                    format!("no fetched owner branch {dev}"),
                );
            }
            Ok(false) => {}
            Err(e) => pass.note(SharedStatus::FetchFailed, e),
        }
        if let Err(e) = remember_published_owner_branch(db, git, repo.id, root, &dev, expected) {
            pass.note(SharedStatus::FetchFailed, e);
            return pass;
        }
    }
    // T-000243: the owner's own stored setting is the policy (its structure
    // file may still hold the previous value until phase B rewrites it). An
    // `Err` cannot happen here (the owner answers from its own database row),
    // and phase A only steers the fast-forward detection anyway — phase B
    // resolves the policy again under the per-repo guard.
    pass.share_specs = effective_share_specs(db, repo, pass.structure.as_ref()).unwrap_or(true);
    pass.own_branch = own_branch_of(db, repo.id);
    match &pass.own_branch {
        None => pass.note(SharedStatus::NoOwnBranch, ""),
        Some(own) => {
            let mut rec = vec![own.clone()];
            if let Some(s) = &pass.structure {
                rec.extend(s.participants.iter().map(|p| p.branch.clone()));
            }
            pass.recipients = clean_recipients(rec);
        }
    }
    after_fetch(db, git, &mut pass, gen0);
    pass
}

fn remember_published_owner_branch(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    root: &Path,
    dev: &str,
    generation: u64,
) -> Result<(), String> {
    let guard = specs_policy_guard(repo_id);
    let _hold = guard.lock().unwrap();
    if !lifecycle_is_current(repo_id, root, generation) {
        return Err("shared repository changed before recording its fetched branch".into());
    }
    let mut import = ss::read_shared_import(db, repo_id);
    if import.published_owner_branch.as_deref() != Some(dev)
        && git_sync::rev_parse(git, root, &remote_ref(dev))?.is_some()
    {
        import.published_owner_branch = Some(dev.into());
        ss::write_shared_import(db, repo_id, &import)?;
    }
    Ok(())
}

fn phase_a_foreign(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    gh: &str,
    login: &str,
    mode: FetchMode,
    gen0: u64,
    require_chronology: bool,
) -> Option<RepoPass> {
    let mut pass = new_pass(repo, root, login);
    pass.require_chronology = require_chronology;
    fetch_into(git, &mut pass, mode);
    let pinned = ss::read_shared_import(db, repo.id).pinned_dev_branch;
    let admins = ss::AdminVerified::load(db);
    let topology_unavailable = |reason: &str| {
        let guard = specs_policy_guard(repo.id);
        let _hold = guard.lock().unwrap();
        if lifecycle_is_current(repo.id, root, gen0 + u64::from(pass.own_bumps)) {
            let _ = super::topology::unavailable(db, repo.id, reason);
        }
    };
    if !pass.net_ok {
        topology_unavailable("source owner ref is unavailable");
    }
    let found = match ss::discover_structure(git, root, gh, pinned.as_deref(), &admins) {
        Ok(f) => f,
        Err(e) => {
            topology_unavailable("source owner structure is unavailable");
            if mode == FetchMode::Always {
                pass.issue(
                    repo_issue(Code::ManagedFileFailed, repo)
                        .target(STRUCTURE_REL_PATH)
                        .detail(e.clone()),
                );
                // T-000243 review (second pass): discovery failed outright —
                // the render must not fall back to the work-tree copy either.
                pass.structure_refused = Some(e);
                return Some(pass);
            }
            return None;
        }
    };
    match found {
        DiscoverOutcome::NotFound => {
            topology_unavailable("the source owner structure is absent");
            let st = db.get_shared_state(repo.id).ok();
            let mut expected = gen0 + u64::from(pass.own_bumps);
            if st.is_some_and(|s| s.shared_role.is_some() || s.shared_status.is_some()) {
                // Repo is ordinary again (spec R15). The clear belongs to no
                // pass — but it IS a lifecycle transition gated on THIS
                // pass's generation AND on the NotFound still being true:
                // a republish accepted meanwhile leaves the generation
                // unchanged (pin and role already matched), so the
                // observation itself is re-checked under the same hold —
                // clearing on a stale NotFound would erase a live role
                // (T-000243 review, seventeenth pass). Its bumps carry
                // forward so the pin cleanup below is gated on the RESULT,
                // not the input.
                let guard = specs_policy_guard(repo.id);
                let _g = guard.lock().unwrap();
                if lifecycle_is_current(repo.id, root, expected)
                    && matches!(
                        ss::discover_structure(git, root, gh, pinned.as_deref(), &admins),
                        Ok(DiscoverOutcome::NotFound)
                    )
                {
                    expected += foreign_state_cleanup_locked(db, repo.id, root, expected);
                }
            }
            // Facts decide whether anything is left to clean up (nothing, for a repo
            // that never carried a structure). No pass survives this branch,
            // so the cleanup's bumps need no carrying.
            let _ = drop_stale_structure(db, git, repo, root, pass.net_ok, expected);
            None
        }
        DiscoverOutcome::Untrusted(reason) => {
            topology_unavailable("the source owner structure is untrusted");
            // Refused for lack of a verification? Ask about every non-owner
            // main the files name.
            for l in ss::candidate_admin_logins(git, root, gh, pinned.as_deref()) {
                pass.ask_admin_check(gh, &l);
            }
            pass.note_untrusted(reason.clone());
            // T-000243 review (second pass): the refusal survives to the
            // render (see `structure_state_of`): the `.gitignore` render is
            // refused with this reason instead of re-reading the work tree,
            // whose stale policy is what the refusal just rejected.
            pass.structure_refused = Some(reason);
            Some(pass)
        }
        DiscoverOutcome::Found(s, source) => {
            // Trusted through a verification? Re-verify it on every sync.
            pass.ask_admin_check(gh, &s.main.login);
            if let Some(pointer) = &s.topology {
                if ss::is_valid_repo_full_name(&pointer.anchor) {
                    pass.ask_admin_check(&pointer.anchor, &s.main.login);
                }
            }
            // A structure whose main is this very install while shared mode is
            // off here: this install switched it off. (The owner's repos never
            // get here -- `owned_by_me` skips them -- but a verified admin's do.)
            if ss::derive_role(Some(&s), Some(login)) == Some(Role::Main) {
                return None;
            }
            // T-000243 review (fifteenth pass): applying the discovered
            // structure mutates project assignments — a stale pass must not
            // write them. Guarded and freshness-checked like every other
            // lifecycle mutation; a skipped apply simply lets the newer
            // lifecycle's own pass do it.
            // T-000243 review (seventeenth pass): generation equality alone
            // does not prove the OBSERVED structure is still current — a
            // republish accepted meanwhile can leave pin and role (and so
            // the generation) unchanged. Re-run the authoritative discovery
            // under the same hold and apply only while it still yields the
            // very structure this pass discovered.
            // T-000243 review (eighteenth pass): a failed revalidation
            // abandons the WHOLE acceptance — applying the structure yet
            // still deriving its role would write a lifecycle from an
            // observation that is no longer authoritative. The apply, the
            // pin and the role write share this one hold, so nothing can
            // interleave between them either; pinning is this pass's own
            // lifecycle transition, counted so the seal forgives it.
            let role = {
                let guard = specs_policy_guard(repo.id);
                let _g = guard.lock().unwrap();
                let observation_current =
                    lifecycle_is_current(repo.id, root, gen0 + u64::from(pass.own_bumps))
                        && matches!(
                            ss::discover_structure(git, root, gh, pinned.as_deref(), &admins),
                            Ok(DiscoverOutcome::Found(ref s2, _)) if *s2 == s
                        );
                if !observation_current {
                    return None;
                }
                if s.topology.is_some() || super::topology::has_source(db, repo.id).unwrap_or(false)
                {
                    let result = if pass.fetched {
                        (|| {
                            if source == ss::SOURCE_WORKTREE {
                                return Err("no committed owner source ref for topology".into());
                            }
                            maintenance::verify_bound_origin(git, root, gh)?;
                            let tip =
                                git_sync::rev_parse(git, root, &remote_ref(&s.main.dev_branch))?
                                    .ok_or("the source owner ref is absent")?;
                            super::topology::observe(db, git, repo, root, &s.main.dev_branch, &tip)
                        })()
                    } else {
                        Ok(())
                    };
                    if let Err(e) = result {
                        let _ = super::topology::unavailable(db, repo.id, &e);
                        pass.issue(
                            repo_issue(Code::ManagedFileFailed, repo)
                                .target(super::topology::PATH)
                                .detail(e),
                        );
                    }
                }
                if let Err(e) = ss::apply_structure_locally(db, repo.id, &s) {
                    pass.issue(
                        repo_issue(Code::ManagedFileFailed, repo)
                            .target(STRUCTURE_REL_PATH)
                            .detail(e),
                    );
                }
                if pinned.is_none() && ss::pin_after_accept(db, repo.id, &s).is_ok() {
                    bump_lifecycle_generation(repo.id, root);
                    pass.own_bumps += 1;
                }
                ss::derive_role(Some(&s), Some(login)).map(|role| {
                    let expected = gen0 + u64::from(pass.own_bumps);
                    pass_role_transition_locked(&mut pass, db, Some(role.as_str()), expected);
                    role
                })
            };
            let Some(role) = role else {
                return Some(pass);
            };
            pass.role = Some(role);
            let expected = gen0 + u64::from(pass.own_bumps);
            register_driver(git, &mut pass, expected);
            pass.own_branch = own_branch_of(db, repo.id);
            let main_dev = s.main.dev_branch.clone();
            // T-000262: a pending helper always talks to the main's dev —
            // including when its configured branch IS dev or none is set:
            // the join request names the branch it chose (dev included) and
            // `NoOwnBranch` now means "nothing to name", never "no
            // transport". The old `own == dev ⇒ own_branch = None` filter
            // made a pending-on-dev install a dead pass: no request, no
            // merge, approval only by manual `git pull`.
            match (&pass.own_branch, role) {
                (None, Role::Pending) => {
                    pass.note(SharedStatus::NoOwnBranch, "");
                    pass.recipients = clean_recipients(vec![main_dev]);
                }
                (None, _) => pass.note(SharedStatus::NoOwnBranch, ""),
                (Some(own), Role::Contributor) => {
                    pass.recipients = clean_recipients(vec![own.clone(), main_dev]);
                }
                (Some(_), _) => {
                    pass.recipients = clean_recipients(vec![main_dev]);
                }
            }
            if role == Role::Pending {
                pass.note(SharedStatus::PendingApproval, "");
            }
            if role == Role::Contributor {
                remove_own_stale_request(git, &pass, gen0 + u64::from(pass.own_bumps));
            }
            // Р16: this install does not render rule copies here; copies an
            // earlier version (or the time before the join) left untracked
            // would stop the owner's from being fast-forwarded in.
            if role != Role::Main {
                drop_untracked_rule_copies(git, repo.id, root, gen0 + u64::from(pass.own_bumps));
            }
            // T-000243: the helper takes the specs policy from the very
            // structure that gave it the role, before any path is computed.
            // Phase A only steers the fast-forward detection with it; phase B
            // resolves the policy again under the per-repo guard.
            pass.share_specs = effective_share_specs(db, repo, Some(&s)).unwrap_or(true);
            pass.structure = Some(s);
            after_fetch(db, git, &mut pass, gen0);
            Some(pass)
        }
    }
}

/// Does `rev` exist and carry `.sdh/project.json`? `None` when `rev` is unknown.
fn tracks_structure(git: &GitBinary, root: &Path, rev: &str) -> Option<bool> {
    if !matches!(git_sync::rev_parse(git, root, rev), Ok(Some(_))) {
        return None;
    }
    Some(matches!(
        git_sync::blob_sha_at(git, root, rev, STRUCTURE_REL_PATH),
        Ok(Some(_))
    ))
}

/// Delete the tracked `.sdh/` files from the checked-out `branch` with a commit.
/// `Ok(false)` when nothing is tracked. The files are put back on a failure.
fn remove_sdh_from_checked_out(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    sdh: &[String],
    login: &str,
) -> Result<bool, String> {
    let tracked = ls_files_tracked(git, root, sdh)?;
    if tracked.is_empty() {
        return Ok(false);
    }
    let (_, body) = commit_message(login);
    remove_sdh_files(root, &tracked);
    let paths: Vec<PathBuf> = tracked.iter().map(PathBuf::from).collect();
    match commit_paths(
        git,
        root,
        branch,
        &paths,
        REMOVAL_SUBJECT,
        Some(&body),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    ) {
        Ok(CommitOutcome::Committed { .. }) => Ok(true),
        other => {
            let _ = git_bytes(git, root, &["checkout", "HEAD"], &tracked);
            match other {
                Err(e) => Err(e),
                _ => Ok(false),
            }
        }
    }
}

/// BUG-3, contributor side. The condition is read from facts, not from the cached
/// role (which the switch-off clears at once): the pinned dev branch exists on
/// origin and no longer carries `.sdh/project.json`, while this contributor's own
/// branch -- or origin's copy of it -- still does. A pull request from such a
/// branch would switch sharing back on in the dev branch, so the file is deleted
/// from it (commit on the current branch, plumbing otherwise) and the branch is
/// pushed, best effort. Every step that fails leaves the facts as they are, so the
/// next sync does it again; the pin is dropped only once neither the branch, its
/// origin copy nor the work tree carries the file (until then it also keeps the
/// work-tree file from being taken for a live structure).
fn drop_stale_structure(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    net_ok: bool,
    expected_gen: u64,
) -> u64 {
    // T-000243 review (tenth pass): the WHOLE cleanup — the switch-off
    // evidence check, the deletion commits, the pushes and the pin
    // settlement — runs under the policy guard. Every lifecycle writer
    // needs the same guard, so the generation cannot move while it is
    // held: the freshness check below stays valid for every step, and a
    // republished structure can never be deleted by an obsolete pass.
    // Returns how many lifecycle bumps it performed: the caller's own
    // pass must count them or it seals itself stale (T-000243 review,
    // sixteenth pass).
    let guard = specs_policy_guard(repo.id);
    let _g = guard.lock().unwrap();
    if !lifecycle_is_current(repo.id, root, expected_gen) {
        return 0;
    }
    let mut imp = ss::read_shared_import(db, repo.id);
    let Some(pin) = imp.pinned_dev_branch.clone() else {
        return 0;
    };
    if !repo_ready(git, root) {
        return 0;
    }
    // The switch-off must be established by origin's pinned dev branch itself.
    if tracks_structure(git, root, &remote_ref(&pin)) != Some(false) {
        return 0;
    }
    // The guard is already held — `finish` must NOT re-acquire it.
    let finish = |db: &AppDb, _imp: &mut ss::SharedImport| -> u64 {
        if !root.join(STRUCTURE_REL_PATH).exists() {
            // Clearing the pin is a lifecycle transition gated on the pin
            // still being the one the evidence was gathered for — a newer
            // accept may have pinned a different dev branch meanwhile.
            let mut fresh = ss::read_shared_import(db, repo.id);
            if fresh.pinned_dev_branch.as_deref() != Some(pin.as_str()) {
                return 0;
            }
            fresh.pinned_dev_branch = None;
            if ss::write_shared_import(db, repo.id, &fresh).is_ok() {
                // T-000241: the repo left the share — its proposal rows
                // and seq marks have nothing left to describe.
                let _ = db.delete_rule_proposal_state(repo.id);
                bump_lifecycle_generation(repo.id, root);
                return 1;
            }
        }
        0
    };
    let Some(own) = own_branch_of(db, repo.id) else {
        return finish(db, &mut imp);
    };
    let sdh = sdh_tracked_paths();
    let login = db.github_login().unwrap_or_default();
    let remote = remote_ref(&own);
    let cur = current_branch(git, root).ok().flatten();
    let is_current = cur.as_deref().is_some_and(|c| same_branch(c, &own));
    if tracks_structure(git, root, &local_ref(&own)) != Some(true)
        && tracks_structure(git, root, &remote) != Some(true)
    {
        return finish(db, &mut imp);
    }

    // Bring a local copy that only lags up to origin's first (the owner may have
    // removed the file there already; a contributor may have pushed more).
    let local = git_sync::rev_parse(git, root, &local_ref(&own))
        .ok()
        .flatten();
    let remote_sha = git_sync::rev_parse(git, root, &remote).ok().flatten();
    if let Some(remote_sha) = &remote_sha {
        match &local {
            None => {
                let _ = git_sync::fast_forward_ref(git, root, &own, &remote);
            }
            Some(l) if l != remote_sha => {
                if git_sync::is_ancestor(git, root, l, remote_sha).unwrap_or(false) {
                    if is_current {
                        if !shared_paths_dirty(git, root, &sdh).unwrap_or(true) {
                            let _ = git_sync::merge_ff_only(git, root, &remote);
                        }
                    } else {
                        let _ = git_sync::fast_forward_ref(git, root, &own, &remote);
                    }
                }
            }
            _ => {}
        }
    }
    if tracks_structure(git, root, &local_ref(&own)) == Some(true) {
        let removed = if is_current {
            remove_sdh_from_checked_out(git, root, &own, &sdh, &login)
        } else {
            remove_sdh_from_branch(git, root, &own, &sdh, &login)
        };
        if !matches!(removed, Ok(true)) {
            return 0;
        }
    }
    if net_ok && remote_sha.is_some() {
        let _ = git_sync::push_branches(git, root, REMOTE, &[own.as_str()]);
    }
    if tracks_structure(git, root, &local_ref(&own)) != Some(true)
        && tracks_structure(git, root, &remote) != Some(true)
    {
        return finish(db, &mut imp);
    }
    0
}

/// The owner's deletion of `.sdh/` was committed but not pushed: push it now.
/// The repo is not shared any more; this is the only thing left to do for it.
fn retry_disabling(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    gen0: u64,
) -> Option<RepoPass> {
    let imp = ss::read_shared_import(db, repo.id);
    let dev = imp.disabling.clone()?;
    let mut pass = new_pass(repo, root, "");
    if !net_slot(NetKind::Push, repo.id, root, min_net_interval()) {
        return None;
    }
    // The comparison below and the push both need an up-to-date view of origin.
    if let Err(e) = git_sync::fetch(git, root, REMOTE) {
        pass.note(SharedStatus::FetchFailed, e.to_string());
        return Some(pass);
    }
    #[cfg(test)]
    retry_post_fetch_probe(repo.id, root);
    // T-000243 review (eleventh pass): from here on the retry MUTATES —
    // branch fast-forwards/resets, fresh deletion commits, the push. All of
    // it runs under the policy guard, gated on the generation the retry was
    // created under: a re-enable (or any newer lifecycle) that landed during
    // the fetch makes this retry obsolete BEFORE the first mutation, not
    // just before the database cleanup.
    let guard = specs_policy_guard(repo.id);
    let _g = guard.lock().unwrap();
    if lifecycle_generation(repo.id, root) != gen0 {
        return None;
    }
    let imp_now = ss::read_shared_import(db, repo.id);
    if imp_now.disabling.as_deref() != Some(dev.as_str()) {
        return None;
    }
    // The dev branch and the participant branches whose deletion is pending.
    let mut branches: Vec<String> = vec![dev.clone()];
    branches.extend(imp_now.disabling_branches.iter().cloned());
    let branches = clean_recipients(branches);
    let sdh = sdh_tracked_paths();
    let login = db.github_login().unwrap_or_default();
    let mut to_push: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for b in &branches {
        // A branch origin moved past meanwhile (a contributor pushed first) is
        // brought up to origin's copy and the deletion is made again on top, so
        // the push is a fast-forward and not a permanent rejection.
        if let Err(e) = refresh_pending_removal(git, root, b, &sdh, &login) {
            failures.push(format!("{}: {}", b, e));
            continue;
        }
        let Ok(Some(local)) = git_sync::rev_parse(git, root, &local_ref(b)) else {
            continue; // the branch is gone: nothing to push
        };
        let remote = git_sync::rev_parse(git, root, &remote_ref(b))
            .ok()
            .flatten();
        if remote.as_deref() != Some(local.as_str()) {
            to_push.push(b.clone());
        }
    }
    if to_push.is_empty() {
        if failures.is_empty() {
            // The clear bumps the generation; the pass is dropped either
            // way, so there is no settlement left to account for.
            let _ = clear_disabling_locked(db, repo.id, root);
            return None;
        }
        pass.note(SharedStatus::PushFailed, failures.join("; "));
        return Some(pass);
    }
    let refs: Vec<&str> = to_push.iter().map(String::as_str).collect();
    match git_sync::push_branches(git, root, REMOTE, &refs) {
        Ok(results)
            if failures.is_empty()
                && results
                    .iter()
                    .all(|(_, o)| matches!(o, PushOutcome::Pushed | PushOutcome::UpToDate)) =>
        {
            let _ = clear_disabling_locked(db, repo.id, root);
            None
        }
        Ok(results) => {
            failures.push(format!("{:?}", results));
            pass.note(SharedStatus::PushFailed, failures.join("; "));
            Some(pass)
        }
        Err(e) => {
            failures.push(e.to_string());
            pass.note(SharedStatus::PushFailed, failures.join("; "));
            Some(pass)
        }
    }
}

/// Before a pending deletion is pushed again: if origin moved past the local copy
/// of `branch`, bring the local copy up to origin's (fast-forward when it only
/// lags; when it has diverged, reset it -- keeping a backup -- provided every
/// local-only commit is ours) and make the deletion again on top. A branch that
/// is equal to or ahead of origin is pushable as it is.
fn refresh_pending_removal(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    sdh: &[String],
    login: &str,
) -> Result<(), String> {
    let remote = remote_ref(branch);
    let (Some(remote_sha), Some(local_sha)) = (
        git_sync::rev_parse(git, root, &remote)?,
        git_sync::rev_parse(git, root, &local_ref(branch))?,
    ) else {
        return Ok(());
    };
    if local_sha == remote_sha || git_sync::is_ancestor(git, root, &remote_sha, &local_sha)? {
        return Ok(());
    }
    let is_current = current_branch(git, root)?
        .as_deref()
        .is_some_and(|c| same_branch(c, branch));
    if git_sync::is_ancestor(git, root, &local_sha, &remote_sha)? {
        if is_current {
            git_sync::merge_ff_only(git, root, &remote)?;
        } else {
            git_sync::fast_forward_ref(git, root, branch, &remote)?;
        }
    } else {
        if is_current {
            return Err(format!(
                "it has diverged from origin/{}: merge it first",
                branch
            ));
        }
        let tip = local_tip_if_ours(git, root, branch)?
            .ok_or_else(|| "it holds commits that are not sync commits".to_string())?;
        if !reset_to_origin(git, root, branch, &tip)? {
            return Err("it moved meanwhile".into());
        }
    }
    if is_current {
        remove_sdh_from_checked_out(git, root, branch, sdh, login)?;
    } else {
        remove_sdh_from_branch(git, root, branch, sdh, login)?;
    }
    Ok(())
}

/// Caller holds `specs_policy_guard(repo_id)` — the clear and the
/// generation bump are already atomic with `finish`'s freshness check.
fn clear_disabling_locked(db: &AppDb, repo_id: i64, root: &Path) -> Result<(), String> {
    let mut imp = ss::read_shared_import(db, repo_id);
    imp.disabling = None;
    imp.disabling_branches.clear();
    ss::write_shared_import(db, repo_id, &imp)?;
    db.set_shared_status(repo_id, None)
        .map_err(|e| e.to_string())?;
    bump_lifecycle_generation(repo_id, root);
    Ok(())
}

/// `gen0` is the lifecycle generation the retry pass was created under:
/// only THAT operation may clear the marker. A newer disable / re-enable /
/// another retry's cleanup bumped the generation meanwhile — clearing then
/// would erase work this retry does not own (T-000243 review, seventh pass).
/// Returns `Ok(true)` when the marker was actually cleared.
/// Production clears go through `retry_disabling`'s guard-held section;
/// this wrapper remains for the generation-gate regression test.
#[cfg(test)]
fn clear_disabling(db: &AppDb, repo_id: i64, root: &Path, gen0: u64) -> Result<bool, String> {
    let guard = specs_policy_guard(repo_id);
    let _guard = guard.lock().unwrap();
    if lifecycle_generation(repo_id, root) != gen0 {
        return Ok(false);
    }
    clear_disabling_locked(db, repo_id, root)?;
    Ok(true)
}

/// Writes the merge-driver config into the checkout — a mutation, so it is
/// gated on the pass's freshness under the policy guard like every other
/// phase-A side effect (T-000243 review, seventeenth pass).
fn register_driver(git: &GitBinary, pass: &mut RepoPass, expected: u64) {
    let guard = specs_policy_guard(pass.repo.id);
    let _g = guard.lock().unwrap();
    if !lifecycle_is_current(pass.repo.id, &pass.root, expected) {
        return;
    }
    match register_merge_driver(git, &pass.root) {
        Ok(_) => pass.driver_ready = true,
        Err(e) => {
            let issue = repo_issue(Code::ManagedFileFailed, &pass.repo)
                .target(".git/config")
                .detail(e);
            pass.issue(issue);
        }
    }
}

/// Recipients in order, case-insensitively deduplicated; names git or the
/// structure rules would not accept (and `master` / `main`) are dropped.
fn clean_recipients(list: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for b in list {
        let b = b.trim().to_string();
        if !ss::is_valid_branch_name(&b) || out.iter().any(|x| same_branch(x, &b)) {
            continue;
        }
        out.push(b);
    }
    out
}

/// A pending helper's own request file is no longer wanted once the helper is a
/// contributor; remove it when git does not track it. The tracked check and
/// the delete run under the policy guard: a concurrent pass's fast-forward
/// may have made the file tracked since this pass last looked, and deleting
/// a tracked file would publish its removal (T-000243 review, fifteenth
/// pass — same check-then-delete race as `drop_untracked_rule_copies`).
fn remove_own_stale_request(git: &GitBinary, pass: &RepoPass, expected: u64) {
    let rel = request_rel_path(&pass.login);
    let abs = pass.root.join(&rel);
    if !abs.is_file() {
        return;
    }
    let guard = specs_policy_guard(pass.repo.id);
    let _g = guard.lock().unwrap();
    // T-000243 review (sixteenth pass): serializing is not enough — a repath
    // that landed since the pass captured its generation makes this delete
    // obsolete even though the mutex is free. Skip it on the detached
    // checkout; the pass seals stale at `finish` regardless.
    if !lifecycle_is_current(pass.repo.id, &pass.root, expected) {
        return;
    }
    let tracked = spawn_cmd(&git.0)
        .args(["ls-files", "--error-unmatch", "--", &rel])
        .current_dir(&pass.root)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(true);
    if !tracked {
        let _ = std::fs::remove_file(abs);
    }
}

/// Р16 / BUG-1: delete the rule copies in `docs/sdh_skills/` that this install
/// rendered itself -- `sdh-*.md` files git does not track. A contributor's
/// install renders none there any more, and the owner's committed ones cannot
/// be fast-forwarded over untracked files. Approval markers, reason files and
/// anything else are left alone. Skipped when git cannot say what is tracked.
/// The tracked set and the deletes run under the policy guard: a concurrent
/// pass's fast-forward may have made a copy tracked since this pass last
/// looked, and deleting a tracked file would publish its removal on the next
/// commit (T-000243 review, fifteenth pass).
fn drop_untracked_rule_copies(git: &GitBinary, repo_id: i64, root: &Path, expected: u64) {
    let guard = specs_policy_guard(repo_id);
    let _g = guard.lock().unwrap();
    // T-000243 review (sixteenth pass): same freshness gate as
    // `remove_own_stale_request` — a repathed pass must not delete files on
    // the checkout it no longer owns.
    if !lifecycle_is_current(repo_id, root, expected) {
        return;
    }
    let dir = root.join(SKILLS_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let Ok(tracked) = ls_files_tracked(git, root, &[SKILLS_DIR.to_string()]) else {
        return;
    };
    let tracked: HashSet<String> = tracked.into_iter().collect();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("sdh-") && name.ends_with(".md")) {
            continue;
        }
        if !matches!(entry.file_type(), Ok(t) if t.is_file()) {
            continue;
        }
        if !tracked.contains(&format!("{}/{}", SKILLS_DIR, name)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Move the local branch back onto origin's, keeping the old tip in
/// `refs/sdh-backup/<branch>`. `observed` is the tip `local_tip_if_ours` judged
/// to hold nothing but our own sync commits: it is the compare-and-swap old
/// value of both ref updates, so a branch that moved since the judgement is
/// left alone. The branch must not be checked out in any worktree (re-checked
/// here). `Ok(false)` when the ref moved meanwhile.
fn reset_to_origin(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    observed: &str,
) -> Result<bool, String> {
    git_sync::refuse_checked_out(git, root, branch, "it cannot be reset")?;
    let target = git_sync::rev_parse(git, root, &remote_ref(branch))?
        .ok_or_else(|| format!("origin/{} does not exist", branch))?;
    let backup = format!("refs/sdh-backup/{}", branch);
    let old_backup = git_sync::rev_parse(git, root, &backup)?;
    if !git_sync::update_ref_cas(git, root, &backup, observed, old_backup.as_deref())? {
        return Ok(false);
    }
    git_sync::update_ref_cas(git, root, &local_ref(branch), &target, Some(observed))
}

/// Recheck the bindings each phase; only immutable tip reads may be reused.
fn check_pass_protocol(git: &GitBinary, pass: &mut RepoPass) -> bool {
    let result = (|| {
        let dev = pass
            .structure
            .as_ref()
            .map(|s| &s.main.dev_branch)
            .or(pass.own_branch.as_ref());
        let mut refs = vec!["HEAD".to_owned()];
        for b in pass.recipients.iter().chain(dev.into_iter()) {
            refs.extend([local_ref(b), remote_ref(b)]);
        }
        for tip in existing_tips(git, &pass.root, &refs)? {
            if !pass.protocol_by_tip.contains_key(&tip) {
                let marker = protocol_blob(git, &pass.root, &tip)?;
                pass.protocol_by_tip.insert(tip, marker);
            }
        }
        pass.owner_protocol = None;
        if let Some(dev) = dev.filter(|_| pass.role == Some(Role::Main)) {
            if let Some(tip) = git_sync::rev_parse(git, &pass.root, &local_ref(dev))? {
                pass.owner_protocol = pass
                    .protocol_by_tip
                    .get(&tip)
                    .ok_or_else(|| format!("{dev} moved during protocol check"))?
                    .clone()
                    .map(|sha| (tip, sha));
            }
        }
        Ok::<_, String>(())
    })();
    if let Err(e) = result {
        pass.issue(
            repo_issue(Code::ManagedFileFailed, &pass.repo)
                .target(PROTOCOL_PATH)
                .detail(e),
        );
        pass.halt = true;
    }
    !pass.halt
}

fn interrupted_activation(
    db: &AppDb,
    git: &GitBinary,
    pass: &RepoPass,
) -> Result<Option<activation_retry::Residue>, String> {
    let Some(structure) = pass
        .structure
        .as_ref()
        .filter(|_| pass.role == Some(Role::Main) && pass.owner_protocol.is_none())
    else {
        return Ok(None);
    };
    let branch = &structure.main.dev_branch;
    let Some(tip) = git_sync::rev_parse(git, &pass.root, &remote_ref(branch))? else {
        return Ok(None);
    };
    let Some(checkout) = git_sync::transport::checkout(git, &pass.root, branch)? else {
        return Ok(None);
    };
    let Some(residue) = activation_retry::detect(git, &checkout, &tip, &structure.main.login)?
    else {
        return Ok(None);
    };
    if !pass.fetched || !pass.net_ok {
        return Err("interrupted activation needs a fresh owner fetch".into());
    }
    activation_structure(db, git, &pass.repo, &pass.root, &tip, structure)?;
    if !repo_ready(git, &checkout) {
        return Err("activation checkout has an operation in progress".into());
    }
    Ok(Some(residue))
}

/// A held activation must not hold back this installation's own version.
/// Publish directly over the checked remote tip without reading the checkout.
fn publish_version_during_activation_hold(
    db: &AppDb,
    git: &GitBinary,
    pass: &mut RepoPass,
) -> Result<(), String> {
    publish_held_writer_version(db, git, pass, &own_app_version_body())
}

fn publish_held_writer_version(
    db: &AppDb,
    git: &GitBinary,
    pass: &mut RepoPass,
    version: &str,
) -> Result<(), String> {
    if !pass.fetched || !pass.net_ok || !ss::is_valid_request_login(&pass.login) {
        return Ok(());
    }
    let Some(s) = pass.structure.as_ref() else {
        return Ok(());
    };
    let branch = match pass.role {
        Some(Role::Main) if ss::logins_equal(&s.main.login, &pass.login) => &s.main.dev_branch,
        Some(Role::Contributor) => {
            let Some(writer) = s
                .participants
                .iter()
                .find(|p| ss::logins_equal(&p.login, &pass.login))
            else {
                return Ok(());
            };
            &writer.branch
        }
        _ => return Ok(()),
    };
    let tracking = remote_ref(branch);
    let Some(enrolled_tip) = git_sync::rev_parse(git, &pass.root, &tracking)? else {
        return Ok(());
    };
    let canonical = remote_ref(&s.main.dev_branch);
    let Some(dev_tip) = git_sync::rev_parse(git, &pass.root, &canonical)? else {
        return Ok(());
    };
    let trusted = trusted_owner_structure(db, git, &pass.repo, &pass.root, &dev_tip)?;
    if trusted.main != s.main || trusted.participants != s.participants {
        return Err("enrollment changed while preparing version publication".into());
    }
    let path = app_version_rel_path(&pass.login);
    let (subject, body) = commit_message(&pass.login);
    // Update the enrolled ref first; the owner must never see the new
    // canonical record as a substitute for an older enrolled record.
    let targets = std::iter::once((branch, &tracking, &enrolled_tip)).chain(
        (!same_branch(branch, &s.main.dev_branch)
            && pass
                .recipients
                .iter()
                .any(|b| same_branch(b, &s.main.dev_branch)))
        .then_some((&s.main.dev_branch, &canonical, &dev_tip)),
    );
    for (branch, reference, tip) in targets {
        if git_sync::show_file_capped(git, &pass.root, tip, &path, MAX_APP_VERSION_BYTES)?
            .as_deref()
            == Some(version.as_bytes())
        {
            continue;
        }
        let Some(next) = git_sync::commit_files_onto_rev(
            git,
            &pass.root,
            tip,
            &[FileChange {
                rel_path: path.clone().into(),
                content: Some(FileContent::Bytes(version.as_bytes().to_vec())),
            }],
            &format!("{subject}\n\n{body}"),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )?
        else {
            continue;
        };
        if git_sync::rev_parse(git, &pass.root, reference)?.as_deref() != Some(tip.as_str()) {
            return Err(format!("{branch}: fetched tip changed; version will retry"));
        }
        let outcomes =
            git_sync::push_refs_checked(git, &pass.root, REMOTE, &[(&next, branch, Some(tip))])
                .map_err(|e| e.to_string())?;
        match outcomes.as_slice() {
            [(_, PushOutcome::Pushed)] => pass.committed = true,
            [(_, PushOutcome::UpToDate)] => {}
            [(_, PushOutcome::RejectedNonFastForward)] => {
                return Err(format!("{branch}: origin moved; version will retry"));
            }
            [(_, PushOutcome::RejectedProtected(e) | PushOutcome::RejectedOther(e))] => {
                return Err(e.clone());
            }
            _ => return Err(format!("{branch}: unexpected version publication result")),
        }
    }
    Ok(())
}

fn history_version(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    login: &str,
) -> Result<Option<String>, String> {
    Ok(git_sync::show_file_capped(
        git,
        root,
        tip,
        &app_version_rel_path(login),
        MAX_APP_VERSION_BYTES,
    )?
    .and_then(|bytes| parse_app_version(std::str::from_utf8(&bytes).ok()?)))
}

fn history_replay_available(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    owner: &str,
) -> Result<bool, String> {
    if version_gte(env!("CARGO_PKG_VERSION"), HISTORY_REPAIR_MIN_VERSION) {
        return Ok(true);
    }
    Ok(history_version(git, root, tip, owner)?
        .is_some_and(|version| version_gte(&version, HISTORY_REPAIR_MIN_VERSION)))
}

fn history_version_blockers(
    git: &GitBinary,
    root: &Path,
    structure: &ProjectStructure,
    pinned: &BTreeMap<String, String>,
) -> Result<Vec<String>, String> {
    let dev = &pinned[&structure.main.dev_branch];
    let mut blockers = version_blockers(git, root, dev, structure, HISTORY_REPAIR_MIN_VERSION);
    for writer in &structure.participants {
        let version = match pinned.get(&writer.branch) {
            Some(tip) => history_version(git, root, tip, &writer.login)?,
            None => None,
        };
        if !version
            .as_deref()
            .is_some_and(|v| version_gte(v, HISTORY_REPAIR_MIN_VERSION))
        {
            blockers.push(format!(
                "{} on {}: {} (need >= v{})",
                writer.login,
                writer.branch,
                version.as_deref().unwrap_or("no version record"),
                HISTORY_REPAIR_MIN_VERSION
            ));
        }
    }
    Ok(blockers)
}

/// Reconcile published snapshots before the usual merge/import path.
/// A repair is a fast-forward on each fetched branch, not a publication of
/// the local checkout. The next pass consumes those commits normally.
fn repair_published_history(
    db: &AppDb,
    git: &GitBinary,
    pass: &mut RepoPass,
) -> Result<bool, String> {
    if !pass.fetched || !pass.net_ok || pass.role != Some(Role::Main) {
        return Ok(false);
    }
    let Some(structure) = pass.structure.as_ref() else {
        return Ok(false);
    };
    let root = &pass.root;
    let dev_branch = &structure.main.dev_branch;
    if !pass
        .own_branch
        .as_deref()
        .is_some_and(|branch| same_branch(branch, dev_branch))
        || !pass
            .recipients
            .iter()
            .any(|branch| same_branch(branch, dev_branch))
    {
        return Ok(false);
    }
    let Some(dev) = git_sync::rev_parse(git, root, &remote_ref(dev_branch))? else {
        return Ok(false);
    };
    let Some(marker) = protocol_blob(git, root, &dev)? else {
        return Ok(false);
    };
    let mut protocol = crate::sync::edit_clocks::parse_protocol(&cat_blob(git, root, &marker)?)?;
    let v2 = protocol.chronology >= RECOVERED_CHRONOLOGY_VERSION;
    if !v2 && !history_replay_available(git, root, &dev, &structure.main.login)? {
        return Ok(false);
    }
    let trusted = activation_structure(db, git, &pass.repo, root, &dev, structure)?;
    let mut pinned = BTreeMap::from([(dev_branch.clone(), dev.clone())]);
    for participant in &trusted.participants {
        if !pass
            .recipients
            .iter()
            .any(|branch| same_branch(branch, &participant.branch))
        {
            return Err(format!(
                "{}: enrolled branch is not an authorized repair recipient",
                participant.branch
            ));
        }
        let Some(tip) = git_sync::rev_parse(git, root, &remote_ref(&participant.branch))? else {
            return Err(format!("{}: missing fetched history", participant.branch));
        };
        pinned.insert(participant.branch.clone(), tip);
    }
    let origin =
        edit_history::ActivationOrigin::find(git, root, &dev, &marker, &trusted.main.login)?;
    let blockers = if v2 {
        Vec::new()
    } else {
        history_version_blockers(git, root, &trusted, &pinned)?
    };
    let enrolled = std::iter::once(&trusted.main.login)
        .chain(trusted.participants.iter().map(|p| &p.login))
        .map(|login| login.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let tips = pinned.values().cloned().collect::<BTreeSet<_>>();
    // Rule/codex content still goes through its owner/proposal authority;
    // participant ancestry does not confer canonical writer rights.
    let scope = plumb_pathspec(Role::Contributor, &pass.login, pass.share_specs);
    let compact_ready = !v2
        && maintenance::check_writers(git, root, &trusted, &pinned, COMPACT_MIN_VERSION).is_ok();
    let migrate = v2 || compact_ready || clock_migration_allowed(git, root, &dev, &trusted);
    let now = unix_now();
    let (_, body) = commit_message(&pass.login);
    let mut updates = Vec::new();
    let upgrade = if !v2 {
        let planned = edit_history::published_recovery_plan(
            git,
            root,
            &dev,
            tips.clone(),
            scope.clone(),
            enrolled.clone(),
            migrate,
            now,
            Some(&origin),
            false,
            None,
        )?;
        blockers.is_empty()
            && (compact_ready
                || planned
                    .holds
                    .iter()
                    .any(|e| e.contains(edit_history::SEED_HOLD)))
    } else {
        false
    };
    let marker_to_install = if upgrade {
        protocol.chronology = RECOVERED_CHRONOLOGY_VERSION;
        Some(edit_history::committed_bytes(
            git,
            root,
            serde_json::to_vec_pretty(&protocol).map_err(|e| e.to_string())?,
            "100644",
        )?)
    } else if v2 {
        Some(FileContent::Blob {
            sha: marker.clone(),
            mode: "100644".into(),
        })
    } else {
        None
    };
    // A pre-fix detached v1 delivery can have matching bytes and clocks on
    // every recipient but retain the unpublished owner's parent binding.
    // Only the canonical owner's own checked-out branch may witness it.
    let candidates = std::cell::LazyCell::new(|| -> Result<Option<ParkedJoin>, String> {
        if !upgrade
            || !ss::logins_equal(&pass.login, &trusted.main.login)
            || !current_branch(git, root)?.is_some_and(|branch| same_branch(&branch, dev_branch))
        {
            return Ok(None);
        }
        let head = git_sync::rev_parse(git, root, &format!("refs/heads/{dev_branch}"))?
            .ok_or("missing local owner branch")?;
        if head == dev {
            Ok(None)
        } else {
            match classify_local_commits(git, root, &head, Some(&dev), true, true, true)? {
                LocalCommits::IncludesParkedJoin(mut parked) => {
                    parked.primaries.retain(|candidate| {
                        ss::logins_equal(&candidate.participant, &trusted.main.login)
                    });
                    Ok(Some(parked))
                }
                _ => Ok(None),
            }
        }
    });
    let local_writer = || {
        candidates
            .as_ref()
            .map(Option::as_ref)
            .map_err(Clone::clone)
    };
    let mut holds = BTreeSet::new();
    for (branch, tip) in &pinned {
        let branch_marker = protocol_blob(git, root, tip)?;
        if marker_to_install.is_none()
            && !same_branch(branch, dev_branch)
            && branch_marker.is_none()
        {
            continue;
        }
        // Publication is detached; checkout safety is rechecked separately
        // when the verified commit is delivered on a later pass.
        let planned = edit_history::published_recovery_plan(
            git,
            root,
            tip,
            tips.clone(),
            scope.clone(),
            enrolled.clone(),
            migrate,
            now,
            Some(&origin),
            v2 || upgrade,
            Some(&local_writer),
        )?;
        let blocked = !planned.holds.is_empty();
        holds.extend(planned.holds);
        let mut changes = planned.changes;
        if let Some(content @ FileContent::Blob { sha, .. }) = &marker_to_install {
            if branch_marker.as_deref() != Some(sha.as_str()) {
                if blocked {
                    if upgrade {
                        return Err(holds.into_iter().collect::<Vec<_>>().join("; "));
                    }
                    continue;
                }
                changes.push(FileChange {
                    rel_path: PROTOCOL_PATH.into(),
                    content: Some(content.clone()),
                });
            }
        }
        if let Some(next) = git_sync::commit_files_onto_rev(
            git,
            root,
            tip,
            &changes,
            &format!("{HISTORY_REPAIR_SUBJECT}\n\n{body}"),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )? {
            updates.push((next, branch, tip));
        }
    }
    let diagnostic = (!holds.is_empty()).then(|| {
        let mut details = holds.into_iter().collect::<Vec<_>>();
        if details.iter().any(|e| e.contains(edit_history::SEED_HOLD)) {
            details.extend(blockers);
        }
        details.join("; ")
    });
    if updates.is_empty() {
        return match diagnostic {
            Some(e) => Err(e),
            None => Ok(false),
        };
    }
    for (branch, tip) in &pinned {
        if git_sync::rev_parse(git, root, &remote_ref(branch))?.as_deref() != Some(tip.as_str()) {
            return Err(format!(
                "{branch}: history changed while preparing repair; retry after fetch"
            ));
        }
    }
    let refs: Vec<_> = updates
        .iter()
        .map(|(next, branch, tip)| (next.as_str(), branch.as_str(), Some(tip.as_str())))
        .collect();
    let results =
        git_sync::push_refs_checked_atomic(git, root, REMOTE, &refs).map_err(|e| e.to_string())?;
    if results.len() != refs.len()
        || results
            .iter()
            .any(|(_, outcome)| !matches!(outcome, PushOutcome::Pushed | PushOutcome::UpToDate))
    {
        return Err("a fetched branch refused history repair; retry after fetch".into());
    }
    if let Some(e) = diagnostic {
        report_clock_diags(pass, vec![e]);
        pass.activation_hold = true;
    }
    Ok(true)
}

/// Recheck the pass generation under the policy guard before advancing refs
/// or importing into the database: the checkout may have been rebound during fetch.
fn after_fetch(db: &AppDb, git: &GitBinary, pass: &mut RepoPass, gen0: u64) {
    let Some(role) = pass.role else { return };
    let recipients = pass.recipients.clone();
    #[cfg(test)]
    after_fetch_probe(pass.repo.id, &pass.root);
    {
        let guard = specs_policy_guard(pass.repo.id);
        let _g = guard.lock().unwrap();
        // A lifecycle that landed during the fetch (disable, re-enable,
        // approval, repath) makes every side effect below obsolete — the
        // branch resets AND the import/canon tail. The pass seals stale at
        // `finish` regardless (T-000243 review, fourteenth pass).
        if lifecycle_is_current(pass.repo.id, &pass.root, gen0 + u64::from(pass.own_bumps)) {
            // T-000248: the current branch, the tree readiness and the policy
            // pathspec are read under the same hold that mutates — a repath
            // or a foreign checkout between the fetch and the merge must not
            // drive an action on a stale observation.
            if !repo_ready(git, &pass.root) || !check_pass_protocol(git, pass) {
                if pass.require_chronology {
                    pass.halt = true;
                }
                return;
            }
            if pass.require_chronology {
                // Keep the existing explicit join action, but do not make
                // its announcement a carrier for clocked files.
                if pass.role == Some(Role::Pending) {
                    if let Err(e) = maintenance::publish_pending_request(db, git, pass) {
                        pass.issue(
                            repo_issue(Code::ManagedFileFailed, &pass.repo)
                                .target(REQUESTS_REL_DIR)
                                .detail(e),
                        );
                        pass.halt = true;
                    }
                    return;
                }
                if let Err(reason) = maintenance::require_published(db, git, &pass.repo, &pass.root)
                {
                    report_clock_diags(pass, vec![chronology_proof(reason)]);
                    pass.halt = true;
                    return;
                }
            }
            match interrupted_activation(db, git, pass) {
                Ok(residue) => pass.activation_residue = residue,
                Err(e) => {
                    pass.issue(
                        repo_issue(Code::SharedClockDegraded, &pass.repo)
                            .target(PROTOCOL_PATH)
                            .detail(e),
                    );
                    pass.activation_hold = true;
                    pass.halt = true;
                    return;
                }
            }
            if pass.activation_residue.is_none() {
                match repair_published_history(db, git, pass) {
                    Ok(false) => {}
                    Ok(true) => {
                        pass.committed = true;
                        pass.halt = true;
                        return;
                    }
                    Err(e) => {
                        report_clock_diags(pass, vec![e]);
                        pass.activation_hold = true;
                        pass.halt = true;
                        return;
                    }
                }
            }
            if let Some(branch) = pass.structure.as_ref().map(|s| &s.main.dev_branch) {
                let result = (|| {
                    let canonical = remote_ref(branch);
                    if let Some(tip) = git_sync::rev_parse(git, &pass.root, &canonical)? {
                        if git_sync::blob_sha_at(git, &pass.root, &tip, STRUCTURE_REL_PATH)?
                            .is_some()
                        {
                            let trusted =
                                trusted_owner_structure(db, git, &pass.repo, &pass.root, &tip)?;
                            if !same_branch(&trusted.main.dev_branch, branch) {
                                return Err(
                                    "refused to bind the driver to a different canonical branch"
                                        .into(),
                                );
                            }
                            let binding = format!("{} {branch}", trusted.main.login);
                            if git_sync::config_get(git, &pass.root, DRIVER_AUTHORITY_KEY)?
                                .as_deref()
                                != Some(binding.as_str())
                            {
                                git_sync::config_set(
                                    git,
                                    &pass.root,
                                    DRIVER_AUTHORITY_KEY,
                                    &binding,
                                )?;
                            }
                        }
                    }
                    Ok::<_, String>(())
                })();
                if let Err(e) = result {
                    report_clock_diags(pass, vec![e]);
                    pass.halt = true;
                    return;
                }
            }
            let cur = current_branch(git, &pass.root).ok().flatten();
            let pathspec = shared_pathspec(role, &pass.login, pass.share_specs);
            // T-000262: merging remote truth into the checked-out branch is
            // separate from publishing to a recipient — a role whose publish
            // list does not include the main's dev still merges it when that
            // is the checked-out branch (a pending or no-own-branch install
            // receives the approval structure without a manual `git pull`).
            // A merge-only target never sets `pass.committed` and is never
            // pushed — phase B keeps iterating `recipients` for that.
            let mut merge_targets = recipients.clone();
            if let (Some(c), Some(s)) = (cur.as_deref(), pass.structure.as_ref()) {
                let main_dev = s.main.dev_branch.as_str();
                if same_branch(c, main_dev)
                    && !merge_targets.iter().any(|t| same_branch(t, main_dev))
                {
                    merge_targets.push(main_dev.to_string());
                }
            }
            for b in &merge_targets {
                if pass.halt {
                    break;
                }
                let merge_only = !recipients.iter().any(|r| same_branch(r, b));
                let remote = remote_ref(b);
                let remote_oid = match git_sync::rev_parse(git, &pass.root, &remote) {
                    Ok(oid) => oid,
                    Err(e) => {
                        pass.blocked.insert(b.to_ascii_lowercase());
                        pass.issue(
                            repo_issue(Code::AutocommitFailed, &pass.repo)
                                .target(b)
                                .detail(e),
                        );
                        continue;
                    }
                };
                let is_current = cur.as_deref().is_some_and(|c| same_branch(c, b));
                if is_current {
                    if remote_oid.is_none() {
                        continue;
                    }
                    let merge = || {
                        ff_current(
                            git,
                            &pass.root,
                            &remote,
                            &pathspec,
                            role,
                            &pass.login,
                            b,
                            pass.driver_ready,
                            merge_only,
                            pass.activation_residue
                                .as_ref()
                                .filter(|r| r.in_checkout(&pass.root)),
                        )
                    };
                    let mut ff = merge();
                    if !merge_only
                        && pass.activation_residue.is_none()
                        && ff
                            .as_ref()
                            .is_err_and(|error| error.contains("snapshot needs edit-clock repair"))
                    {
                        ff = match repair_checkout_clocks(
                            git,
                            &pass.root,
                            b,
                            &remote,
                            &pathspec,
                            &pass.login,
                        ) {
                            Ok(true) => merge(),
                            Ok(false) => ff,
                            Err(error) => Err(error),
                        };
                    }
                    // Every `Ok` reached the stale gate — `Clean` included:
                    // it means the remote is behind ours or carried nothing
                    // stale. Only a git-level `Err` leaves the gate
                    // unevaluated.
                    if ff.is_ok() {
                        pass.stale_checked = true;
                    }
                    if pass.fetched
                        && matches!(
                            ff,
                            Ok(FfResult::Clean
                                | FfResult::Merged
                                | FfResult::ResiduePreserved { .. }
                                | FfResult::Conflict { .. }
                                | FfResult::Stale { .. })
                        )
                    {
                        pass.checked_merges.insert(b.to_ascii_lowercase());
                    }
                    match ff {
                        Ok(FfResult::Clean) => {}
                        Ok(FfResult::ResiduePreserved { merged }) => {
                            pass.activation_residue = None;
                            if merged && !merge_only {
                                pass.committed = true;
                            }
                        }
                        Ok(FfResult::Deferred { reason }) => {
                            // `Some`: a merge-only target's dirt — no phase-B
                            // commit resolves it, so it surfaces as an issue.
                            // `None`: a publish recipient's dirt — phase B
                            // handles it silently.
                            if let Some(reason) = reason {
                                pass.issue(
                                    repo_issue(Code::SharedMergeDeferred, &pass.repo)
                                        .target(b)
                                        .detail(reason),
                                );
                            }
                        }
                        Ok(FfResult::Stale { paths }) => {
                            // Refused before any adoption — a publish
                            // recipient is repaired in phase B (detached
                            // commit on the remote tip); a merge-only target
                            // waits for its publisher.
                            pass.stale_refused.insert(b.to_ascii_lowercase());
                            pass.note_remote_stale(b, &paths);
                        }
                        Ok(FfResult::Merged) => {
                            if !merge_only {
                                pass.committed = true;
                            }
                        }
                        Ok(FfResult::Conflict { files }) => {
                            pass.blocked.insert(b.to_ascii_lowercase());
                            pass.note_conflict(b, &files, true, None);
                        }
                        Ok(FfResult::Refused { reason }) => {
                            pass.blocked.insert(b.to_ascii_lowercase());
                            pass.issue(
                                repo_issue(Code::SharedMergeDeferred, &pass.repo)
                                    .target(b)
                                    .detail(reason),
                            );
                        }
                        Ok(FfResult::Unrestored { reason }) => {
                            pass.issue(
                                repo_issue(Code::AutocommitFailed, &pass.repo)
                                    .target(b)
                                    .detail(reason),
                            );
                            pass.halt = true;
                        }
                        Err(e) => {
                            let issue = repo_issue(Code::AutocommitFailed, &pass.repo).detail(e);
                            pass.issue(issue)
                        }
                    }
                    continue;
                }
                if let Err(e) = settle_recipient(git, pass, b, remote_oid.as_deref(), &pathspec) {
                    pass.blocked.insert(b.to_ascii_lowercase());
                    pass.issue(
                        repo_issue(Code::SharedMergeDeferred, &pass.repo)
                            .target(b)
                            .detail(e),
                    );
                } else if pass.fetched && remote_oid.is_some() {
                    pass.checked_merges.insert(b.to_ascii_lowercase());
                }
            }
            // T-000248: an unrestored merge ends the mutating tail — no
            // import, no proposals, no canon on a tree that cannot be
            // trusted (phase B is skipped in `finish` via `pass.halt`).
            if pass.halt {
                return;
            }
            // T-000243 review (fourteenth pass): the import and the canon
            // adoption are side effects of the same observation — they run
            // inside this hold, gated by the same freshness check. A repath
            // during the fetch can no longer leave this pass importing the
            // old checkout's rows into the new binding's files.
            if let Err(e) = if pass.activation_residue.is_some() || role == Role::Pending {
                Ok(())
            } else {
                import_incoming(db, git, pass.repo.id, &pass.root)
            } {
                // Recurring: `fresh_issues` reports it once until the text changes.
                let issue = repo_issue(Code::ManagedFileFailed, &pass.repo)
                    .target("docs/bug-reports.md")
                    .detail(format!("import of the shared task files: {}", e));
                pass.issue(issue)
            }
            // T-000241: the proposal channel rides the same hold — after the
            // import, before the canon adoption — so its dev-branch reads and
            // writes see the same observation as everything else this pass.
            if let Some(dev_branch) = pass.structure.as_ref().map(|s| s.main.dev_branch.clone()) {
                sync_rule_proposals(db, git, pass, &dev_branch);
            }
            // T-000224 (В4): the owner's committed rule copies are this install's canon.
            if role == Role::Contributor {
                let owner = pass
                    .structure
                    .as_ref()
                    .map(|s| (s.main.login.clone(), s.main.dev_branch.clone()));
                if let Some((main_login, dev_branch)) = owner {
                    match crate::sync::shared_canon::adopt_main_canon(
                        db,
                        git,
                        &pass.repo,
                        &pass.root,
                        &main_login,
                        &dev_branch,
                    ) {
                        Ok(done) => {
                            pass.canon_changed.extend(done.changed);
                            if !done.errors.is_empty() {
                                let issue = repo_issue(Code::ManagedFileFailed, &pass.repo)
                                    .target("docs/sdh_skills/")
                                    .detail(format!(
                                        "canon of the owner's rules: {}",
                                        done.errors.join("; ")
                                    ));
                                pass.issue(issue)
                            }
                        }
                        Err(e) => {
                            let issue = repo_issue(Code::ManagedFileFailed, &pass.repo)
                                .target("docs/sdh_skills/")
                                .detail(format!("canon of the owner's rules: {}", e));
                            pass.issue(issue)
                        }
                    }
                }
            }
        }
    }
}

/// Only a recipient other than the configured checkout's current branch.
/// Determine ancestry before deciding whether a worktree needs a write.
fn settle_recipient(
    git: &GitBinary,
    pass: &mut RepoPass,
    branch: &str,
    remote: Option<&str>,
    paths: &[String],
) -> Result<(), String> {
    let relocate = if let (Some(remote), Some(residue)) = (remote, pass.activation_residue.as_ref())
    {
        same_branch(branch, &residue.branch)
            && residue.overlaps(git, remote)?
            && matches!(
                git_sync::rev_parse(git, &pass.root, &local_ref(branch))?,
                Some(local) if !git_sync::is_ancestor(git, &pass.root, remote, &local)?
            )
    } else {
        false
    };
    if !relocate {
        return settle_recipient_inner(git, pass, branch, remote, paths);
    }
    let residue = pass
        .activation_residue
        .take()
        .expect("classified activation residue");
    let before = git_sync::rev_parse(git, &pass.root, &local_ref(branch))?;
    let result = residue.with_room(git, || {
        if git_sync::rev_parse(git, &pass.root, &local_ref(branch))? != before {
            return Err(format!(
                "{branch}: checkout changed while preserving activation files"
            ));
        }
        settle_recipient_inner(git, pass, branch, remote, paths)?;
        Ok(git_sync::rev_parse(git, &pass.root, &local_ref(branch))? != before)
    });
    if !matches!(result, Ok(true)) {
        pass.activation_residue = Some(residue);
    }
    result.map(|_| ())
}

fn settle_recipient_inner(
    git: &GitBinary,
    pass: &mut RepoPass,
    branch: &str,
    remote: Option<&str>,
    paths: &[String],
) -> Result<(), String> {
    let root = &pass.root;
    let local = git_sync::rev_parse(git, root, &local_ref(branch))?;
    if let Some(remote) = remote {
        if local.as_deref() == Some(remote) {
            return Ok(());
        }
        let base = match local.as_deref() {
            Some(local) => git_sync::merge_base(git, root, local, remote)?,
            None => None,
        };
        if base.as_deref() != Some(remote) {
            if let Some(local) = local.as_deref() {
                let shortcuts = shortcuts::plan(git, root, local, remote, base.as_deref(), paths)?;
                if !shortcuts.stale.is_empty() {
                    pass.stale_refused.insert(branch.to_ascii_lowercase());
                    pass.note_remote_stale(branch, &shortcuts.stale);
                    return Ok(());
                }
                if base.as_deref() != Some(local) {
                    if !commits_are_ours(
                        git,
                        root,
                        local,
                        Some(remote),
                        true,
                        pass.role == Some(Role::Main),
                    )? {
                        pass.detached_only.insert(branch.to_ascii_lowercase());
                        return Ok(());
                    }
                    if !pass.fetched || !pass.driver_ready || base.is_none() {
                        return Err(format!("{branch}: merge requires a fresh fetch, common ancestor and registered driver"));
                    }
                    let msg = format!(
                        "{TRANSPORT_MERGE_SUBJECT}\n\nSDH-Participant: {}",
                        pass.login
                    );
                    let merged = match git_sync::transport::merge_candidate(
                        git,
                        root,
                        branch,
                        local,
                        remote,
                        &msg,
                        SDH_COMMIT_NAME,
                        SDH_COMMIT_EMAIL,
                        &shortcuts.corrections,
                        &shortcuts.whole_file_resolutions,
                    )? {
                        git_sync::transport::Candidate::Merged(sha) => sha,
                        git_sync::transport::Candidate::Conflict { files, worktree } => {
                            pass.blocked.insert(branch.to_ascii_lowercase());
                            pass.note_conflict(branch, &files, false, worktree.as_deref());
                            return Ok(());
                        }
                    };
                    let restores = remote_re_adds(
                        git,
                        root,
                        &merged,
                        remote,
                        base.as_deref(),
                        paths,
                        &shortcuts.keep_absent,
                    )?;
                    let (subject, body) = commit_message(&pass.login);
                    let result = if restores.is_empty() {
                        merged
                    } else {
                        git_sync::commit_files_onto_rev(
                            git,
                            root,
                            &merged,
                            &restores,
                            &format!("{subject}\n\n{body}"),
                            SDH_COMMIT_NAME,
                            SDH_COMMIT_EMAIL,
                        )?
                        .unwrap_or(merged)
                    };
                    if !commits_are_ours(
                        git,
                        root,
                        &result,
                        Some(remote),
                        true,
                        pass.role == Some(Role::Main),
                    )? {
                        return Err(format!(
                            "{branch}: merge would publish non-transport changes"
                        ));
                    }
                    // Historical SDH authorship doesn't grant today's role
                    // permission to publish every path in those old commits.
                    let mut allowed = paths.to_vec();
                    match pass.role {
                        Some(Role::Main) => allowed.push(rp::RULE_DECISIONS_REL_DIR.into()),
                        Some(Role::Contributor) => allowed.push(rp::RULE_PROPOSALS_REL_DIR.into()),
                        _ => {}
                    }
                    let delta = git_bytes(
                        git,
                        root,
                        &["diff", "--no-renames", "--name-only", "-z", remote, &result],
                        &[],
                    )?;
                    if split_nul(&delta)
                        .iter()
                        .any(|p| !path_in_specs(p, &allowed))
                    {
                        pass.detached_only.insert(branch.to_ascii_lowercase());
                        return Ok(());
                    }
                    if git_sync::rev_parse(git, root, &remote_ref(branch))?.as_deref()
                        != Some(remote)
                        || !git_sync::transport::advance(git, root, branch, Some(local), &result)?
                    {
                        return Err(format!("{branch}: tips changed; retry after fetch"));
                    }
                    pass.committed = true;
                    return Ok(());
                }
            }
            if git_sync::rev_parse(git, root, &remote_ref(branch))?.as_deref() != Some(remote)
                || !git_sync::transport::advance(git, root, branch, local.as_deref(), remote)?
            {
                return Err(format!("{branch}: tips changed; retry after fetch"));
            }
            return Ok(());
        }
    }
    if let Some(local) = local {
        if !commits_are_ours(
            git,
            root,
            &local,
            remote,
            true,
            pass.role == Some(Role::Main),
        )? {
            pass.detached_only.insert(branch.to_ascii_lowercase());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// T-000241: the rule-proposal channel's dedicated transport
// ---------------------------------------------------------------------------
//
// Both catalogs are read at the LOCAL tip of the dev branch — unpushed work
// included; origin is consulted only for publication checks. Writes go to the
// dev branch: `commit_paths` when dev is the checked-out branch, the plumbing
// commit when it is checked out nowhere, and `SharedStatus::Blocked` (retry)
// when another worktree holds it — that worktree's files cannot be written
// here. Pushing is the ordinary phase-B `push_recipients`, in which the dev
// branch already rides for both roles.

use crate::models::{proposal_status, RuleProposalFile};
use crate::sync::rule_proposals as rp;

/// Read both catalogs at `rev`, bounded and symlink-free: file name ->
/// (blob sha, parsed artifact). Malformed files are reported as issues and
/// skipped — a bad artifact stops nothing else.
pub(crate) fn read_proposal_catalogs(
    git: &GitBinary,
    root: &Path,
    rev: &str,
    known: &dyn Fn(&str) -> bool,
    issues: &mut Vec<String>,
) -> (
    BTreeMap<String, (String, RuleProposalFile)>,
    BTreeMap<String, (String, crate::models::RuleDecisionFile)>,
) {
    let mut proposals: BTreeMap<String, (String, RuleProposalFile)> = BTreeMap::new();
    let mut decisions: BTreeMap<String, (String, crate::models::RuleDecisionFile)> =
        BTreeMap::new();
    let dirs = [
        rp::RULE_PROPOSALS_REL_DIR.to_string(),
        rp::RULE_DECISIONS_REL_DIR.to_string(),
    ];
    // List immutable object ids AND sizes. Checking the bound before passing
    // an id to cat-file keeps a large artifact out of the batch's stdout.
    let tree = match git_bytes(git, root, &["ls-tree", "-r", "-l", "-z", rev], &dirs) {
        Ok(t) => t,
        Err(e) => {
            issues.push(format!("{}: {}", dirs[0], e));
            return (proposals, decisions);
        }
    };
    let mut counts = [0usize; 2];
    let mut files = Vec::new();
    for record in split_nul(&tree) {
        let Some((meta, path)) = record.split_once('\t') else {
            issues.push(format!("{rev}: invalid catalog tree record"));
            continue;
        };
        let Some(index) = dirs.iter().position(|dir| Path::new(path).starts_with(dir)) else {
            continue;
        };
        let cap = [rp::MAX_PROPOSAL_FILES, rp::MAX_DECISION_FILES][index];
        counts[index] += 1;
        if counts[index] > cap {
            if counts[index] == cap + 1 {
                issues.push(format!("{}: over the {}-file cap", dirs[index], cap));
            }
            continue;
        }
        let mut fields = meta.split_ascii_whitespace();
        let (mode, kind, sha, size) = (fields.next(), fields.next(), fields.next(), fields.next());
        if mode == Some("120000") {
            issues.push(format!("{path}: symlink, skipped"));
        } else if let (Some("blob"), Some(sha), Some(size)) =
            (kind, sha, size.and_then(|s| s.parse::<u64>().ok()))
        {
            if size <= rp::MAX_ARTIFACT_BYTES {
                files.push((path.to_owned(), sha.to_owned(), index == 0));
            } else {
                issues.push(format!(
                    "{path}: blob is too large ({size} bytes, limit {})",
                    rp::MAX_ARTIFACT_BYTES
                ));
            }
        } else {
            issues.push(format!("{path}: unreadable catalog entry"));
        }
    }
    // At most 2 MiB of blob payload per subprocess, independent of catalog size.
    for batch in files.chunks(32) {
        let ids: Vec<_> = batch.iter().map(|(_, sha, _)| sha.as_str()).collect();
        let blobs = match cat_blobs(git, root, &ids) {
            Ok(blobs) => blobs,
            Err(e) => {
                issues.push(format!("{rev}: catalog batch read: {e}"));
                continue;
            }
        };
        for (path, sha, is_proposal) in batch {
            let Some(bytes) = blobs.get(sha) else {
                issues.push(format!("{path}: unreadable catalog blob"));
                continue;
            };
            let file_name = path.rsplit('/').next().unwrap_or(path);
            if *is_proposal {
                match serde_json::from_slice::<RuleProposalFile>(bytes)
                    .map_err(|e| format!("{}: invalid JSON: {}", path, e))
                    .and_then(|p| rp::validate_proposal_file(file_name, &p, known).map(|()| p))
                {
                    Ok(p) => {
                        proposals.insert(file_name.to_string(), (sha.clone(), p));
                    }
                    Err(e) => issues.push(e),
                }
            } else {
                match serde_json::from_slice::<crate::models::RuleDecisionFile>(bytes)
                    .map_err(|e| format!("{}: invalid JSON: {}", path, e))
                    .and_then(|d| rp::validate_decision_file(file_name, &d, known).map(|()| d))
                {
                    Ok(d) => {
                        decisions.insert(file_name.to_string(), (sha.clone(), d));
                    }
                    Err(e) => issues.push(e),
                }
            }
        }
    }
    (proposals, decisions)
}

/// The wire view of one local proposal row.
fn wire_of(p: &crate::models::RuleProposal) -> RuleProposalFile {
    RuleProposalFile {
        format: crate::models::PROPOSAL_FORMAT,
        login: p.login.clone(),
        rule: p.rule.clone(),
        text: p.text.clone(),
        at: p.at.clone(),
        seq: p.seq,
        status: p.status.clone(),
        base_canon_hash: p.base_canon_hash.clone(),
    }
}

/// Where a proposal-channel write may land on the local dev branch
/// (T-000261/D9).
pub(crate) enum DevWriteTip {
    /// The local branch exists and contains the origin tip — write to it.
    Local,
    /// No local branch but the origin tip resolves — the write's base is
    /// the origin tip; the branch is created at `origin + the commit`,
    /// which contains the fetched tip by construction.
    CreateAtOrigin(String),
    /// The local tip does not contain the origin tip (stale or diverged),
    /// or neither ref resolves — the channel forks nothing.
    Blocked,
}

/// The D9 ancestry gate: writes to local `dev` require its tip to contain
/// the fetched origin tip — a stale or diverged local dev is never forked
/// by the proposal channel. `Blocked` when writing would fork or when
/// there is no tip to write onto at all.
pub(crate) fn dev_write_tip(
    git: &GitBinary,
    root: &Path,
    dev_branch: &str,
) -> Result<DevWriteTip, String> {
    let local = git_sync::rev_parse(git, root, &local_ref(dev_branch))?;
    let origin = git_sync::rev_parse(git, root, &remote_ref(dev_branch))?;
    Ok(match (local, origin) {
        (Some(l), Some(o)) => {
            if git_sync::is_ancestor(git, root, &o, &l)? {
                DevWriteTip::Local
            } else {
                DevWriteTip::Blocked
            }
        }
        (Some(_), None) => DevWriteTip::Local,
        (None, Some(o)) => DevWriteTip::CreateAtOrigin(o),
        (None, None) => DevWriteTip::Blocked,
    })
}

/// Commit `changes` on top of `origin_tip` and create `refs/heads/<dev>`
/// at the result — the CreateAtOrigin arm of the write gate: the fresh
/// branch contains the fetched tip by construction. `false` when the ref
/// appeared concurrently or the tree ended up equal.
pub(crate) fn create_dev_at_origin(
    git: &GitBinary,
    root: &Path,
    dev_branch: &str,
    origin_tip: &str,
    changes: &[FileChange],
    message: &str,
    author_name: &str,
    author_email: &str,
) -> Result<bool, String> {
    let Some(new) = git_sync::commit_files_onto_rev(
        git,
        root,
        origin_tip,
        changes,
        message,
        author_name,
        author_email,
    )?
    else {
        return Ok(false);
    };
    git_sync::update_ref_cas(git, root, &format!("refs/heads/{}", dev_branch), &new, None)
}

/// Write `changes` to the dev branch and return the subject used, or report
/// the blockage on the pass. `None` = nothing written (empty, moved, or
/// blocked — the pass notes it and the next sync retries).
fn commit_to_dev(
    git: &GitBinary,
    pass: &mut RepoPass,
    dev_branch: &str,
    changes: &[FileChange],
    subject: &str,
) {
    if changes.is_empty() {
        return;
    }
    let root = pass.root.clone();
    let (_, body) = commit_message(&pass.login);
    // T-000261/D9: the ancestry gate precedes every write path — a local
    // dev that lacks the fetched origin tip is stale or diverged, and the
    // channel never forks it (the merge side of the pass already reported
    // the divergence). This gates the checked-out write too: a worktree
    // commit on a stale base forks the ref exactly like a plumbing one.
    let tip = match dev_write_tip(git, &root, dev_branch) {
        Ok(t) => t,
        Err(e) => {
            pass.note(SharedStatus::Blocked, format!("{}: {}", dev_branch, e));
            return;
        }
    };
    let cur = current_branch(git, &root).ok().flatten();
    if cur.as_deref().is_some_and(|c| same_branch(c, dev_branch)) {
        match tip {
            DevWriteTip::Local => {}
            // Dev is checked out here but its ref does not exist (unborn):
            // a worktree commit would make it a ROOT commit without the
            // fetched truth, and the plumbing alternative cannot create the
            // ref underneath an active checkout. The channel waits.
            _ => {
                pass.note(
                    SharedStatus::Blocked,
                    format!(
                        "{} is checked out but lacks the fetched origin tip — the channel retries after the merge",
                        dev_branch
                    ),
                );
                return;
            }
        }
        // Dev checked out HERE: write the artifacts into the work tree and
        // commit them scoped — foreign work outside our paths is untouched.
        for ch in changes {
            let rel = ch.rel_path.clone();
            match &ch.content {
                Some(content) => {
                    let bytes = match content {
                        FileContent::Bytes(b) => Ok(b.clone()),
                        FileContent::Blob { sha, .. } => cat_blob(git, &root, sha),
                    };
                    let bytes = match bytes {
                        Ok(b) => b,
                        Err(e) => {
                            pass.note(SharedStatus::Blocked, format!("{}: {}", rel.display(), e));
                            return;
                        }
                    };
                    let full = root.join(&rel);
                    if let Some(parent) = full.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Err(e) = std::fs::write(&full, &bytes) {
                        pass.note(SharedStatus::Blocked, format!("{}: {}", rel.display(), e));
                        return;
                    }
                }
                None => {
                    let _ = std::fs::remove_file(root.join(&rel));
                }
            }
        }
        let paths: Vec<PathBuf> = changes.iter().map(|c| c.rel_path.clone()).collect();
        match commit_paths(
            git,
            &root,
            dev_branch,
            &paths,
            subject,
            Some(&body),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        ) {
            Ok(CommitOutcome::Committed { .. }) => {
                pass.committed = true;
            }
            Ok(CommitOutcome::NothingToCommit) => {}
            other => {
                pass.note(
                    SharedStatus::Blocked,
                    format!("commit to {}: {:?}", dev_branch, other),
                );
            }
        }
        return;
    }
    // Dev checked out in ANOTHER worktree: its files cannot be written here
    // (the current-checkout case returned above), and an unborn checkout
    // there means the ref must not be created underneath it either.
    // `refuse_checked_out` already compares ASCII-insensitively across
    // every worktree — it precedes BOTH plumbing arms below.
    if let Err(e) = git_sync::refuse_checked_out(
        git,
        &root,
        dev_branch,
        "the proposal channel retries on the next pass",
    ) {
        pass.note(SharedStatus::Blocked, e);
        return;
    }
    // A missing local branch is created at `origin + the commit`, which
    // contains the fetched tip by construction.
    match tip {
        DevWriteTip::Local => {}
        DevWriteTip::CreateAtOrigin(origin_tip) => {
            match create_dev_at_origin(
                git,
                &root,
                dev_branch,
                &origin_tip,
                changes,
                &format!("{}\n\n{}", subject, body),
                SDH_COMMIT_NAME,
                SDH_COMMIT_EMAIL,
            ) {
                Ok(true) => pass.committed = true,
                Ok(false) => {}
                Err(e) => pass.note(
                    SharedStatus::Blocked,
                    format!("commit to {}: {}", dev_branch, e),
                ),
            }
            return;
        }
        DevWriteTip::Blocked => {
            pass.note(
                SharedStatus::Blocked,
                format!(
                    "local {} lacks the fetched origin tip — the channel retries after the merge",
                    dev_branch
                ),
            );
            return;
        }
    }
    match git_sync::commit_files_to_branch(
        git,
        &root,
        dev_branch,
        changes,
        &format!("{}\n\n{}", subject, body),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    ) {
        Ok(BranchCommit::Committed { .. }) => {
            pass.committed = true;
        }
        Ok(BranchCommit::NothingToCommit) => {}
        Ok(BranchCommit::RefMoved) => {
            pass.note(
                SharedStatus::Blocked,
                format!("{} moved; retried next pass", dev_branch),
            );
        }
        Err(e) => {
            pass.note(
                SharedStatus::Blocked,
                format!("commit to {}: {}", dev_branch, e),
            );
        }
    }
}

/// T-000241 R2: transport the proposal channel for `pass` — inside the
/// after_fetch hold, after the import and before `adopt_main_canon`.
///
/// Contributor side: every own proposal row is resolved against the dev
/// version (pull / upload / no-op), the receipt overlay is refreshed, and
/// `remote_ver` is updated from the confirmed origin snapshot. Main side:
/// pending receipts are written to dev (existing identical ones are reused —
/// retry is idempotent by construction; a conflicting one is an explicit
/// error, never overwritten), `pub_state` is confirmed from origin, and a
/// `proposed` history event is recorded once per newly seen open version.
fn sync_rule_proposals(db: &AppDb, git: &GitBinary, pass: &mut RepoPass, dev_branch: &str) {
    let root = pass.root.clone();
    let known: HashSet<String> = crate::sync::skills::list_skill_templates(db)
        .map(|v| v.into_iter().map(|(name, _)| name).collect())
        .unwrap_or_default();
    let known_fn = |r: &str| known.contains(r);
    let mut issues = Vec::new();
    // T-000261/D6: the union of BOTH dev refs — the origin snapshot joins
    // only when this pass fetched. The early return is "neither rev
    // resolves": a fresh clone may lack a local `dev` ref entirely and
    // still must read the catalogs (and `remote_ver`/`pub_state` still
    // confirm from origin only).
    let cats = proposal_catalogs(git, &root, dev_branch, &known_fn, &mut issues, pass.fetched);
    if !cats.any {
        return;
    }
    let catalog_complete = issues.is_empty();
    for i in issues {
        pass.issue(
            repo_issue(Code::ManagedFileFailed, &pass.repo)
                .target(rp::RULE_PROPOSALS_REL_DIR)
                .detail(i),
        );
    }

    match pass.role {
        Some(Role::Contributor) => {
            contributor_proposals_transport(db, git, pass, dev_branch, &cats);
        }
        Some(Role::Main) => {
            main_decisions_transport(db, git, pass, dev_branch, &cats, catalog_complete);
        }
        _ => {}
    }
}

/// The contributor half: pull / upload own proposals and refresh the
/// receipt overlay — all against the union view (T-000261): the effective
/// proposal version decides pull-vs-upload, and a receipt resolves only
/// when its `decided_rev` names THAT version's alias set (D7).
fn contributor_proposals_transport(
    db: &AppDb,
    git: &GitBinary,
    pass: &mut RepoPass,
    dev_branch: &str,
    cats: &ProposalCatalogs,
) {
    use rp::Effective;
    let rows = db.list_rule_proposals(pass.repo.id).unwrap_or_default();
    let mut uploads: Vec<FileChange> = Vec::new();
    for row in &rows {
        if !ss::logins_equal(&row.login, &pass.login) {
            continue; // Single-writer: only this install's own proposals move.
        }
        let local_wire = wire_of(row);
        let dev = cats.proposals.get(&row.file_name);
        let outcome = match dev {
            Some(u) => rp::effective_version(&local_wire, &u.proposal),
            None => Effective::Local,
        };
        match outcome {
            Effective::Remote => {
                let d = &dev.expect("dev checked above").proposal;
                let _ = db.pull_rule_proposal(
                    pass.repo.id,
                    &row.file_name,
                    row.seq,
                    &row.updated_at,
                    d.seq,
                    &d.status,
                    &d.text,
                    &d.at,
                    d.base_canon_hash.as_deref(),
                );
            }
            Effective::Local => {
                uploads.push(FileChange {
                    rel_path: PathBuf::from(format!(
                        "{}/{}",
                        rp::RULE_PROPOSALS_REL_DIR,
                        row.file_name
                    )),
                    content: Some(FileContent::Bytes(
                        rp::canonical_proposal_json(&local_wire).into_bytes(),
                    )),
                });
            }
            Effective::Same => {}
        }
        // A proposal our login has on dev but no row for — created on
        // another install of the same person: pull it in, still to apply.
        // (Handled below, after this loop.)
        // Receipt overlay: a receipt resolves the EFFECTIVE version only —
        // `decided_rev` must name one of its alias shas; a receipt an older
        // revision closed must not resolve this one (D7).
        if let Some(u) = dev {
            let matching = cats.decisions.entries.values().find(|(_, d)| {
                ss::logins_equal(&d.login, &row.login) && u.effective_shas.contains(&d.decided_rev)
            });
            let _ = db.set_rule_proposal_resolved(
                pass.repo.id,
                &row.file_name,
                matching.map(|(_, d)| {
                    (
                        d.action.as_str(),
                        d.decided_by.as_str(),
                        d.decided_at.as_str(),
                        d.decided_rev.as_str(),
                    )
                }),
            );
        } else {
            let _ = db.set_rule_proposal_resolved(pass.repo.id, &row.file_name, None);
        }
        // remote_ver — the confirmed origin tuple for the GC.
        if let Some((sha, d)) = cats.origin.0.get(&row.file_name) {
            let tuple =
                serde_json::json!({"seq": d.seq, "status": d.status, "sha": sha}).to_string();
            let _ = db.set_rule_proposal_remote_ver(pass.repo.id, &row.file_name, Some(&tuple));
        }
    }
    // Own proposals on dev this install never wrote (same person, another
    // machine): pull in as pending_apply so the local-work sweep applies
    // their text to the canon.
    for (file_name, u) in &cats.proposals {
        let d = &u.proposal;
        if !ss::logins_equal(&d.login, &pass.login) {
            continue;
        }
        if rows.iter().any(|r| r.file_name == *file_name) {
            continue;
        }
        let _ = db.upsert_rule_proposal(&crate::models::RuleProposal {
            repo_id: pass.repo.id,
            file_name: file_name.clone(),
            login: d.login.clone(),
            rule: d.rule.clone(),
            seq: d.seq,
            status: d.status.clone(),
            local_state: crate::models::proposal_local_state::PENDING_APPLY.to_string(),
            text: d.text.clone(),
            at: d.at.clone(),
            resolved_action: None,
            resolved_by: None,
            resolved_at: None,
            resolved_rev: None,
            remote_ver: None,
            base_canon_hash: d.base_canon_hash.clone(),
            updated_at: String::new(),
        });
    }
    commit_to_dev(git, pass, dev_branch, &uploads, PROPOSAL_SUBJECT);
}

/// The owner half: publish pending receipts and confirm `pub_state` from
/// origin; record a `proposed` event once per newly seen open version.
/// The union view decides both (T-000261): an open proposal only origin
/// knows still reaches the owner, and a receipt only origin holds is never
/// republished (D8).
fn main_decisions_transport(
    db: &AppDb,
    git: &GitBinary,
    pass: &mut RepoPass,
    dev_branch: &str,
    cats: &ProposalCatalogs,
    catalog_complete: bool,
) {
    if catalog_complete {
        if let Err(error) =
            advance_rule_decisions(db, git, &pass.repo, &pass.root, dev_branch, cats)
        {
            pass.issue(repo_issue(Code::RuleFailed, &pass.repo).detail(error));
        }
    }
    publish_pending_receipts(db, git, pass, dev_branch, cats);
    // Owner-side `proposed` history: once per newly seen OPEN version —
    // note `(<file> seq <n>)` is the dedup key.
    let mut seen: HashSet<String> = HashSet::new();
    for (file_name, u) in &cats.proposals {
        let d = &u.proposal;
        if d.status != proposal_status::OPEN {
            continue;
        }
        let note = format!("{} seq {}", file_name, d.seq);
        if seen.contains(&note) {
            continue;
        }
        let already = db
            .list_rule_events(&d.rule)
            .unwrap_or_default()
            .iter()
            .any(|e| {
                e.kind == crate::db::rule_event::PROPOSED
                    && e.note.as_deref() == Some(note.as_str())
            });
        if already {
            continue;
        }
        seen.insert(note.clone());
        let label = rule_copy_label_repo(&pass.repo);
        let _ = db.insert_rule_event(
            &d.rule,
            crate::db::rule_event::PROPOSED,
            Some(&label),
            Some(&note),
        );
    }
}

fn advance_rule_decisions(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    dev: &str,
    cats: &ProposalCatalogs,
) -> Result<(), String> {
    let mut errors = Vec::new();
    for a in db
        .list_unfinished_rule_acceptances()
        .map_err(|e| e.to_string())?
    {
        if a.repo_id == repo.id && matches!(a.status.as_str(), "prepared" | "decided") {
            if let Err(e) =
                crate::commands::rule_proposals::advance_acceptance(db, git, root, dev, cats, &a)
            {
                errors.push(e);
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// The publish half of the main-side transport — also the publication
/// sweep's body: write the missing receipts to dev (an identical existing
/// one is reused — retry is idempotent by construction; a conflicting one
/// is an explicit issue, never overwritten), confirm `pub_state` from the
/// origin snapshot only, and mark `overtaken` the rows whose decided
/// revision is no longer the open version on dev — a re-proposal passed
/// them; the immutable receipt still stands where it was committed.
fn publish_pending_receipts(
    db: &AppDb,
    git: &GitBinary,
    pass: &mut RepoPass,
    dev_branch: &str,
    cats: &ProposalCatalogs,
) {
    use crate::models::acceptance_pub_state as ps;
    let Some(owner) = verified_rule_owner(
        db,
        git,
        &pass.repo,
        &pass.root,
        dev_branch,
        cats.tips.1.as_deref(),
    ) else {
        return;
    };
    let mut writes: Vec<FileChange> = Vec::new();
    for a in db.list_publishable_rule_acceptances().unwrap_or_default() {
        if a.repo_id != pass.repo.id {
            continue;
        }
        let name = rp::decision_file_name(&a.rule, &a.proposer_login, &a.decided_rev);
        let Ok(receipt) = serde_json::from_str::<crate::models::RuleDecisionFile>(&a.receipt_json)
        else {
            continue;
        };
        if !ss::logins_equal(&owner, &receipt.decided_by) {
            continue;
        }
        if !db
            .rule_acceptance_matches_binding(
                &a,
                &pass.root.to_string_lossy(),
                pass.repo.github_name.as_deref().unwrap_or_default(),
                dev_branch,
            )
            .unwrap_or(false)
        {
            continue;
        }
        if cats.decisions.conflicts.contains_key(&name) {
            // D8: the refs carry different bytes under this name — a write
            // would join the conflict; the union already surfaced it.
            continue;
        }
        if let Some((_, d)) = cats.origin.1.get(&name) {
            if serde_json::to_string(d).ok().as_deref() == Some(a.receipt_json.as_str()) {
                let paired = a.action == crate::models::decision_action::REJECT
                    || cats.tips.1.as_deref().is_some_and(|tip| {
                        decision_rule_matches(git, &pass.root, tip, &a).unwrap_or(false)
                    });
                if paired {
                    let _ = db.set_rule_acceptance_pub_state(
                        pass.repo.id,
                        &a.rule,
                        &a.proposer_login,
                        &a.decided_rev,
                        ps::PUBLISHED,
                    );
                    continue;
                }
            }
        }
        let already_local = match cats.decisions.entries.get(&name) {
            Some((_, d))
                if serde_json::to_string(d).ok().as_deref() == Some(a.receipt_json.as_str()) =>
            {
                true
            }
            Some((sha, _)) => {
                pass.issue(
                    repo_issue(Code::ManagedFileFailed, &pass.repo)
                        .target(format!("{}/{}", rp::RULE_DECISIONS_REL_DIR, name))
                        .detail(format!(
                            "an immutable receipt at this path holds other bytes ({}): never overwritten",
                            sha
                        )),
                );
                continue;
            }
            None => false,
        };
        if a.action == crate::models::decision_action::ACCEPT {
            let path = format!("docs/sdh_skills/{}.md", a.rule);
            let Ok(Some(canon)) =
                db.get_template_file("_global", &format!("skill.{}.md.tmpl", a.rule))
            else {
                continue;
            };
            if canon.content != a.proposal_text {
                let _ = db.set_rule_acceptance_pub_state(
                    pass.repo.id,
                    &a.rule,
                    &a.proposer_login,
                    &a.decided_rev,
                    ps::OVERTAKEN,
                );
                continue;
            }
            if pass.root.join(format!("{path}.approved")).exists() {
                continue;
            }
            if !writes.iter().any(|c| c.rel_path == Path::new(&path)) {
                match rule_decision_clock(git, &pass.root, dev_branch, &path, &canon.content) {
                    Ok(clock) => writes.extend(clock),
                    Err(error) => {
                        pass.issue(
                            repo_issue(Code::RuleFailed, &pass.repo)
                                .target(&path)
                                .detail(error),
                        );
                        continue;
                    }
                }
                writes.push(FileChange {
                    rel_path: PathBuf::from(&path),
                    content: Some(FileContent::Bytes(canon.content.into_bytes())),
                });
            }
        }
        if !already_local {
            writes.push(FileChange {
                rel_path: PathBuf::from(format!("{}/{}", rp::RULE_DECISIONS_REL_DIR, name)),
                content: Some(FileContent::Bytes(a.receipt_json.into_bytes())),
            });
        }
    }
    if !writes.is_empty()
        && !matches!(
            dev_write_tip(git, &pass.root, dev_branch),
            Ok(DevWriteTip::Blocked)
        )
    {
        pass.force_push_slot = true;
        commit_to_dev(git, pass, dev_branch, &writes, DECISION_SUBJECT);
    }
    // A receipt whose decided revision is no longer the open version on
    // dev was overtaken by a re-proposal: it stops chasing publication.
    // The check covers every decided row, published included — `overtaken`
    // is the receipt's standing, orthogonal to whether origin saw it.
    // T-000261: "the open version" is the EFFECTIVE union version — a
    // receipt whose decided_rev still names that version (any alias) was
    // never overtaken.
    for a in db.list_rule_acceptances(pass.repo.id).unwrap_or_default() {
        if a.pub_state == ps::OVERTAKEN
            || !matches!(
                a.status.as_str(),
                s if s == crate::models::acceptance_status::DECIDED
                    || s == crate::models::acceptance_status::APPLIED
                    || s == crate::models::acceptance_status::RENDERED
                    || s == crate::models::acceptance_status::CONFLICTED
                    || s == crate::models::acceptance_status::SUPERSEDED
            )
        {
            continue;
        }
        let pname = rp::proposal_file_name(&a.rule, &a.proposer_login);
        if cats
            .proposals
            .get(&pname)
            .is_some_and(|u| !u.effective_shas.contains(&a.decided_rev))
        {
            let _ = db.set_rule_acceptance_pub_state(
                pass.repo.id,
                &a.rule,
                &a.proposer_login,
                &a.decided_rev,
                ps::OVERTAKEN,
            );
        }
    }
}

/// The rule is owner-authored, but its copy still needs a journal in a
/// clocked repository. Stamp the actual stored bytes in the receipt commit.
fn rule_decision_clock(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    path: &str,
    text: &str,
) -> Result<Option<FileChange>, String> {
    use crate::sync::edit_clocks::{self, ClockLedger};

    let tip = match dev_write_tip(git, root, dev)? {
        DevWriteTip::Local => git_sync::rev_parse(git, root, &local_ref(dev))?
            .ok_or("the rule branch moved before stamping")?,
        DevWriteTip::CreateAtOrigin(tip) => tip,
        DevWriteTip::Blocked => return Ok(None),
    };
    let Some((_, protocol)) = protocol_at(git, root, &tip)? else {
        return Ok(None);
    };
    let (old, parent) = pinned_mirror_file(git, root, &tip, path)?;
    let new = git_sync::hash_object_write(git, root, path, text.as_bytes())?;
    if old.as_deref() == Some(&new) {
        return Ok(None);
    }
    let before = old
        .as_deref()
        .map(|sha| cat_blob(git, root, sha))
        .transpose()?;
    let after = cat_blob(git, root, &new)?;
    let mut ledger = parent.clone().unwrap_or_else(|| ClockLedger::new(path));
    let location = if protocol.compact() {
        ledger.format = edit_clocks::COMPACT_FORMAT_VERSION;
        edit_clocks::compact_ledger_path(path)?
    } else {
        edit_clocks::ledger_path(path)
    };
    let mut src = stamp_src_marker(&tip, path);
    if protocol.chronology >= edit_clocks::RECOVERED_CHRONOLOGY_VERSION {
        src.insert(1, '2');
    }
    let now = unix_now();
    let mut edits = ClockLedger::new(path);
    crate::sync::clock_stamp::stamp_whole_file_change(
        before.as_deref(),
        Some(&after),
        &mut edits,
        now,
        &src,
    );
    crate::sync::clock_stamp::apply_worktree_edits(&mut ledger, parent.as_ref(), edits, now)?;
    Ok(Some(FileChange {
        rel_path: location.into(),
        content: Some(FileContent::Bytes(ledger.serialize()?.into_bytes())),
    }))
}

fn decision_rule_matches(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    row: &crate::models::RuleAcceptance,
) -> Result<bool, String> {
    let path = format!("docs/sdh_skills/{}.md", row.rule);
    let expected = git_sync::hash_object_compute(git, root, &path, row.proposal_text.as_bytes())?;
    Ok(git_sync::blob_sha_at(git, root, tip, &path)?.as_deref() == Some(&expected))
}

/// T-000241: the publication sweep outside a sync pass (startup + list) —
/// retries this repo's pending/blocked receipts against the CURRENT local
/// dev tip and the last-seen origin snapshot. No fetch: the next real sync
/// confirms whatever this sweep could not. Serialized on the policy guard
/// like every other dev writer. Returns the issues it ran into.
pub(crate) fn sweep_rule_publications(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    dev_branch: &str,
) -> Vec<String> {
    let guard = specs_policy_guard(repo.id);
    let _g = guard.lock().unwrap();
    let login = db.github_login().unwrap_or_default();
    let mut pass = new_pass(repo, root, &login);
    pass.role = Some(Role::Main);
    let known: HashSet<String> = crate::sync::skills::list_skill_templates(db)
        .map(|v| v.into_iter().map(|(name, _)| name).collect())
        .unwrap_or_default();
    let known_fn = |r: &str| known.contains(r);
    let mut issues = Vec::new();
    // T-000261: the union view — the last-seen origin ref is read as-is
    // (no fetch here), and a repo without a local `dev` ref still confirms
    // `pub_state` from origin.
    let cats = proposal_catalogs(git, root, dev_branch, &known_fn, &mut issues, true);
    if !cats.any {
        return issues;
    }
    publish_pending_receipts(db, git, &mut pass, dev_branch, &cats);
    issues.extend(
        pass.issues
            .iter()
            .map(|i| i.detail.clone().unwrap_or_else(|| format!("{:?}", i.code))),
    );
    issues
}

/// `rule_copy_label` — pub(crate) re-use without duplicating the impl.
fn rule_copy_label_repo(repo: &Repository) -> String {
    crate::sync::skills::rule_copy_label(repo)
}

/// The outcome of settling the CURRENT branch against `remote` — richer
/// than the old bool since a true divergence now attempts a merge itself
/// (T-000248).
enum FfResult {
    /// Up-to-date, fast-forwarded, or deferred on dirty shared paths — the
    /// pass continues without a merge.
    Clean,
    /// T-000262: the merge could not run because shared files are dirty —
    /// `Some` for a merge-only target (no phase-B commit resolves the dirt
    /// for an install that publishes nothing, so it surfaces as an issue),
    /// `None` for a publish recipient whose dirt phase B handles silently.
    Deferred { reason: Option<String> },
    /// A merge commit landed on the current branch — the pass counts it as
    /// its commit (phase B pushes it like any sync commit).
    Merged,
    /// A successful checkout update displaced an interrupted activation.
    ResiduePreserved { merged: bool },
    /// The merge hit real conflicts; it was aborted and the restore verified.
    Conflict { files: Vec<String> },
    /// The merge attempt was refused or failed before completing — the repo
    /// was either never touched or verified restored.
    Refused { reason: String },
    /// The attempt left the repo unverified — the rest of this pass must not
    /// mutate it (`RepoPass::halt`).
    Unrestored { reason: String },
    /// T-000260/D5b: the remote tip restores file content the shared
    /// timeline superseded before the merge-base — merging it would install
    /// stale bytes. NOT `Refused`: a generic refusal would stamp
    /// `needs_manual_merge` and arm the Merge button, which bypasses this
    /// gate and installs exactly the refused content.
    Stale { paths: Vec<String> },
}

/// The commit message of a sync-created merge: `SDH-Participant:` marks a
/// participant install's commit (`participants_activity` reads the trailer —
/// a pending helper is a participant too). The owner's merges need no
/// trailer — its commits are not looked up by login. An empty login never
/// writes a trailer at all. The "Merge" button uses the same builder.
fn sync_merge_msg(role: Role, login: &str, upstream: &str) -> String {
    let base = format!("merge {}", upstream);
    match role {
        Role::Contributor | Role::Pending if !login.is_empty() => {
            format!("{}\n\nSDH-Participant: {}", base, login)
        }
        _ => base,
    }
}

/// Staged (index) paths outside `pathspec` — a merge commit is built from
/// the index, so foreign staged changes would silently ride into it.
fn foreign_staged_paths(
    git: &GitBinary,
    root: &Path,
    pathspec: &[String],
) -> Result<Vec<String>, String> {
    let out = git_bytes(git, root, &["diff", "--cached", "--name-only", "-z"], &[])?;
    let mut foreign = Vec::new();
    for raw in out.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let p = String::from_utf8_lossy(raw).into_owned();
        let covered = pathspec
            .iter()
            .any(|s| p == *s || p.starts_with(&format!("{}/", s.trim_end_matches('/'))));
        if !covered {
            foreign.push(p);
        }
    }
    Ok(foreign)
}

/// The in-process stale-remote gate (T-000260/D5b-gate): merge-ort adopts
/// `theirs` whenever ours' blob equals the merge-base's — exactly the shape
/// of a stale writer restoring pre-base bytes (a descendant commit, so no
/// provenance rule can see it). For every task file in that shape the
/// ancestor history decides whether theirs' content predates the
/// merge-base's own; flagged paths are refused as `RemoteFileStale`, never
/// silently installed.
fn stale_remote_paths(
    git: &GitBinary,
    root: &Path,
    ours_rev: &str,
    remote: &str,
    merge_base: Option<&str>,
    pathspec: &[String],
) -> Vec<String> {
    let mut stale = Vec::new();
    for path in pathspec {
        let Some(kind) = kind_for_path(path) else {
            continue;
        };
        // Only the file git itself would hand to `theirs` needs a check:
        // ours unchanged since the merge-base. A remote deletion is never
        // stale (an absent theirs cannot restore old bytes).
        let (Ok(Some(ours_sha)), Ok(Some(theirs_sha))) = (
            git_sync::blob_sha_at(git, root, ours_rev, path),
            git_sync::blob_sha_at(git, root, remote, path),
        ) else {
            continue;
        };
        if ours_sha == theirs_sha {
            continue;
        }
        let base_sha =
            merge_base.and_then(|mb| git_sync::blob_sha_at(git, root, mb, path).ok().flatten());
        if base_sha.as_deref() != Some(ours_sha.as_str()) {
            continue;
        }
        let Ok(ours) = cat_blob(git, root, &ours_sha) else {
            continue;
        };
        let Ok(theirs) = cat_blob(git, root, &theirs_sha) else {
            continue;
        };
        // `base == ours`: the gate ran only because ours' blob is the
        // merge-base's — normalizing it once serves both roles.
        let (Ok(base), Ok(theirs)) = (
            String::from_utf8(normalize(ours)),
            String::from_utf8(normalize(theirs)),
        ) else {
            continue;
        };
        let ancestors = merge_base
            .map(|mb| ancestor_states(git, root, mb, path))
            .unwrap_or_default();
        if has_stale_remote_state(kind, &base, &theirs, &ancestors) {
            stale.push(path.clone());
        }
    }
    stale
}

/// Would `git merge <remote>` produce exactly HEAD's tree AND is every
/// commit the remote holds past HEAD this install's own republication?
/// Both halves are required. The tree check alone cannot tell a detached
/// shared-only publication made from this very state (T-000256 — merging
/// it anyway mints a merge commit every pass while the local tip stays
/// unpushable) from a FOREIGN commit whose tree happens to end at bytes
/// HEAD lacks: a participant's `.ack` marker re-dropped after a revision
/// reset merges to "deletion wins", so the endpoint diff reports nothing
/// even though the remote's ancestry must still be adopted. The
/// `SDH-Participant:` trailer answers whose commits the remote is made
/// of; anything not signed by this install fails open to the real merge.
fn merge_result_is_ours(git: &GitBinary, root: &Path, remote: &str, login: &str) -> bool {
    let me = login.trim().to_ascii_lowercase();
    if me.is_empty() {
        return false;
    }
    let Ok(out) = spawn_cmd(&git.0)
        .args([
            "log",
            remote,
            "--not",
            "HEAD",
            "--format=%(trailers:key=SDH-Participant,valueonly,separator=%x2C)",
        ])
        .current_dir(root)
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let mut any = false;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        any = true;
        if !line.trim().eq_ignore_ascii_case(&me) {
            return false;
        }
    }
    if !any {
        return false;
    }
    let Ok(out) = spawn_cmd(&git.0)
        .args(["merge-tree", "--write-tree", "HEAD", remote])
        // merge-tree does not export the outer input to its inner drivers.
        // Both callers supply the pinned post-fetch oid.
        .env(format!("GITHEAD_{remote}"), remote)
        .current_dir(root)
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(tree) = text.lines().next().map(str::trim) else {
        return false;
    };
    matches!(
        git_sync::rev_parse(git, root, "HEAD^{tree}"),
        Ok(Some(t)) if t == tree
    )
}

/// After a clean merge ort's endpoint diff can still hide remote work: a
/// path ours deleted after the merge base and the remote re-added ends at
/// the base's blob, so "theirs unchanged" lets our deletion win — the
/// remote's post-base event survives only as ancestry. Honor what the
/// tree comparison cannot see: any shared path the remote touched since
/// the merge base and still holds is checked out into the worktree, where
/// phase B's commit records it as new shared content (the `.ack` marker a
/// participant re-drops after a revision reset rides exactly this lane).
/// A path the remote did NOT touch since the base is the base version we
/// retracted — the deletion stands and there is nothing to adopt.
fn adopt_remote_re_adds(
    git: &GitBinary,
    root: &Path,
    remote: &str,
    merge_base: Option<&str>,
    pathspec: &[String],
    keep_absent: &BTreeSet<String>,
) -> Result<(), String> {
    for change in remote_re_adds(git, root, "HEAD", remote, merge_base, pathspec, keep_absent)? {
        let out = spawn_cmd(&git.0)
            .args(["checkout", remote, "--"])
            .arg(&change.rel_path)
            .current_dir(root)
            .output()
            .map_err(|e| format!("git checkout failed to start: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git checkout {}: {}",
                change.rel_path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    Ok(())
}

fn remote_re_adds(
    git: &GitBinary,
    root: &Path,
    merged: &str,
    remote: &str,
    merge_base: Option<&str>,
    pathspec: &[String],
    keep_absent: &BTreeSet<String>,
) -> Result<Vec<FileChange>, String> {
    let mut active = None;
    let mut restores = Vec::new();
    for (path, (mode, sha)) in ls_tree_with_modes(git, root, remote, pathspec)?
        .into_iter()
        .filter(|(p, _)| !is_excluded_file(p) && !keep_absent.contains(p))
    {
        // An existing tree or gitlink also owns this path, not only a blob.
        if git_sync::blob_sha_at(git, root, merged, &path)?.is_some() {
            continue;
        }
        let clocked = if uses_whole_file_clock(&path) {
            match active {
                Some(value) => value,
                None => *active.insert(protocol_active_in(git, root, &[merged, remote])?),
            }
        } else {
            false
        };
        let verdict = if clocked {
            clock_verdict_for_adopt(git, root, merged, remote, &path, &sha)?
        } else {
            None
        };
        let touched = match verdict {
            // The clock verdict is unconditional post-activation (T-000274).
            Some(adopt) => adopt,
            None => match merge_base {
                None => true,
                Some(mb) => {
                    let out = spawn_cmd(&git.0)
                        .args([
                            "log",
                            "-1",
                            "--format=%H",
                            remote,
                            "--not",
                            mb,
                            "--",
                            path.as_str(),
                        ])
                        .current_dir(root)
                        .output()
                        .map_err(|e| format!("git log failed to start: {}", e))?;
                    if !out.status.success() {
                        return Err(format!(
                            "git log exit {}: {}",
                            out.status,
                            String::from_utf8_lossy(&out.stderr)
                        ));
                    }
                    !String::from_utf8_lossy(&out.stdout).trim().is_empty()
                }
            },
        };
        if touched {
            restores.push(FileChange {
                rel_path: path.into(),
                content: Some(FileContent::Blob { sha, mode }),
            });
        }
    }
    Ok(restores)
}

/// Bring the CURRENT branch up to `remote`: fast-forward when it is only
/// behind, attempt `git merge` when it truly diverged (T-000248 — the manual
/// "Merge" button remains for real conflicts). `expected` is the branch the
/// caller believes is checked out — the merge helper re-checks it right
/// before merging so a checkout changed between the probe and this call
/// refuses instead of merging the wrong upstream. `driver_ready` gates the
/// attempt: without the merge driver a both-sides-changed shared file
/// conflicts textually. A dirty shared path waits for phase B either way
/// (`shared_paths_dirty`), and a staged path outside the shared set refuses —
/// it must not ride into the merge commit. Before any merge the stale-remote
/// gate refuses paths the `ours == base` shortcut would install stale
/// (T-000260/D5b).
fn ff_current(
    git: &GitBinary,
    root: &Path,
    remote: &str,
    pathspec: &[String],
    role: Role,
    login: &str,
    expected: &str,
    driver_ready: bool,
    merge_only: bool,
    residue: Option<&activation_retry::Residue>,
) -> Result<FfResult, String> {
    let local = git_sync::rev_parse(git, root, "HEAD")?.ok_or("no local tip")?;
    let incoming = git_sync::rev_parse(git, root, remote)?.ok_or("no upstream tip")?;
    if git_sync::is_ancestor(git, root, &incoming, &local)? {
        return Ok(FfResult::Clean);
    }
    if let Some(residue) = residue {
        if residue.overlaps(git, &incoming)? {
            let mut outcome = None;
            let installed = residue.with_room(git, || {
                verify_merge_inputs(git, root, expected, &local, remote, &incoming)?;
                if git_sync::is_ancestor(git, root, &local, &incoming)? {
                    // Keep the stale-snapshot preflight, but use the
                    // activation installer rather than a plain Git FF.
                    let plan =
                        shortcuts::plan(git, root, &local, &incoming, Some(&local), pathspec)?;
                    if !plan.stale.is_empty() {
                        outcome = Some(FfResult::Stale { paths: plan.stale });
                        return Ok(false);
                    }
                    if let Some(deferred) =
                        merge_deferred(git, root, remote, login, pathspec, merge_only, None)?
                    {
                        outcome = Some(deferred);
                        return Ok(false);
                    }
                    verify_merge_inputs(git, root, expected, &local, remote, &incoming)?;
                    let installed = git_sync::transport::install_current(
                        git, root, expected, &local, &incoming,
                    )?;
                    outcome = Some(if installed {
                        FfResult::Clean
                    } else {
                        FfResult::Refused {
                            reason: "activation checkout changed".into(),
                        }
                    });
                    return Ok(installed);
                }
                let result = ff_current(
                    git,
                    root,
                    remote,
                    pathspec,
                    role,
                    login,
                    expected,
                    driver_ready,
                    merge_only,
                    None,
                )?;
                let installed = matches!(result, FfResult::Merged);
                outcome = Some(result);
                Ok(installed)
            })?;
            if installed {
                return Ok(FfResult::ResiduePreserved {
                    merged: matches!(outcome, Some(FfResult::Merged)),
                });
            }
            return outcome.ok_or_else(|| "missing activation checkout result".into());
        }
    }
    // The stale gate precedes even the dirty-worktree deferral: it reads
    // only rev data, so a deferred pass still flags (and thereby retains)
    // the stale verdict it could not act on (T-000260/D5b). A pure
    // fast-forward adopts `theirs` wholesale and a merge's `ours == base`
    // shortcut does the same per file — the same check guards both paths.
    let merge_base = git_sync::merge_base(git, root, &local, &incoming)?;
    let shortcuts = match shortcuts::plan(
        git,
        root,
        &local,
        &incoming,
        merge_base.as_deref(),
        pathspec,
    ) {
        Ok(plan) => plan,
        Err(error) => {
            if !merge_only
                && residue.is_none()
                && binding_repair_hold(&error)
                && adopt_detached_manual_bindings(
                    git, root, expected, remote, &local, &incoming, pathspec, role, login,
                )?
            {
                return Ok(FfResult::Merged);
            }
            return Err(error);
        }
    };
    if !shortcuts.stale.is_empty() {
        return Ok(FfResult::Stale {
            paths: shortcuts.stale,
        });
    }
    if merge_base.as_deref() != Some(local.as_str()) {
        // True divergence: both sides moved.
        if let Some(deferred) =
            merge_deferred(git, root, remote, login, pathspec, merge_only, residue)?
        {
            return Ok(deferred);
        }
        if !driver_ready {
            return Ok(FfResult::Refused {
                reason: "the merge driver is not registered".to_string(),
            });
        }
        let foreign = foreign_staged_paths(git, root, pathspec)?;
        if !foreign.is_empty() {
            return Ok(FfResult::Refused {
                reason: format!(
                    "staged changes outside the shared paths would join the merge: {}",
                    foreign.join(", ")
                ),
            });
        }
        let transport = !merge_only
            && !login.is_empty()
            && commits_are_ours(git, root, &local, Some(&incoming), true, role == Role::Main)?;
        if !transport
            && shortcuts.corrections.is_empty()
            && merge_result_is_ours(git, root, &incoming, login)
        {
            return Ok(FfResult::Clean);
        }
        let msg = if transport {
            format!("{TRANSPORT_MERGE_SUBJECT}\n\nSDH-Participant: {login}")
        } else {
            sync_merge_msg(role, login, remote)
        };
        return Ok(
            match merge_checked(
                git,
                root,
                expected,
                &local,
                remote,
                &incoming,
                &msg,
                &shortcuts.corrections,
                &shortcuts.whole_file_resolutions,
            )? {
                MergeAttempt::UpToDate => FfResult::Clean,
                MergeAttempt::Merged => {
                    adopt_remote_re_adds(
                        git,
                        root,
                        &incoming,
                        merge_base.as_deref(),
                        pathspec,
                        &shortcuts.keep_absent,
                    )?;
                    FfResult::Merged
                }
                MergeAttempt::Conflict { files } => FfResult::Conflict { files },
                MergeAttempt::Failed {
                    reason,
                    restore: RestoreState::Unconfirmed,
                } => FfResult::Unrestored { reason },
                MergeAttempt::Failed { reason, .. } => FfResult::Refused { reason },
            },
        );
    }
    if let Some(deferred) = merge_deferred(git, root, remote, login, pathspec, merge_only, residue)?
    {
        return Ok(deferred);
    }
    verify_merge_inputs(git, root, expected, &local, remote, &incoming)?;
    // Git's ordinary fast-forward may overwrite an ignored, untracked
    // draft. This scope can become tracked while a checkout is offline.
    // Do not relocate or overwrite such a draft as part of generic sync.
    if req_lanes::changes_checkout_artifact(git, root, &local, &incoming)? {
        return if git_sync::transport::install_current(git, root, expected, &local, &incoming)? {
            Ok(FfResult::Clean)
        } else {
            Ok(FfResult::Refused {
                reason: "remote REQ checkout changed before adoption".into(),
            })
        };
    }
    match git_sync::merge_ff_only(git, root, &incoming)? {
        FfOutcome::Diverged => Ok(FfResult::Refused {
            reason: "diverged after the ancestry checks".to_string(),
        }),
        _ => Ok(FfResult::Clean),
    }
}

fn verify_merge_inputs(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    local: &str,
    upstream: &str,
    remote: &str,
) -> Result<(), String> {
    if !current_branch(git, root)?.is_some_and(|b| same_branch(&b, branch))
        || git_sync::rev_parse(git, root, "HEAD")?.as_deref() != Some(local)
        || git_sync::rev_parse(git, root, upstream)?.as_deref() != Some(remote)
    {
        return Err("merge inputs changed; retry after fetch".into());
    }
    Ok(())
}

fn binding_repair_hold(error: &str) -> bool {
    error.contains("no proven clock for") || error.contains("snapshot needs edit-clock repair")
}

/// Adopt a proved rebind of the checkout's own previously published edit.
/// Ordinary Git and merge drivers still require fully verified inputs.
fn adopt_detached_manual_bindings(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    upstream: &str,
    local: &str,
    remote: &str,
    paths: &[String],
    role: Role,
    login: &str,
) -> Result<bool, String> {
    if local == remote
        || !git_bytes(
            git,
            root,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=normal",
            ],
            &[],
        )?
        .is_empty()
    {
        return Ok(false);
    }
    let remote_commit = git_bytes(
        git,
        root,
        &[
            "--no-replace-objects",
            "show",
            "-s",
            "--format=%P%n%s%n%(trailers:key=SDH-Participant,valueonly)",
            remote,
        ],
        &[],
    )?;
    let text = std::str::from_utf8(&remote_commit).map_err(|e| e.to_string())?;
    let mut lines = text.lines();
    let Some(parent) = lines
        .next()
        .filter(|line| !line.is_empty() && !line.contains(' '))
    else {
        return Ok(false);
    };
    if lines.next() != Some("chore(sdh-sync): sync shared files")
        || !lines
            .next()
            .is_some_and(|writer| ss::logins_equal(writer, login))
        || lines.any(|line| !line.is_empty())
        || !git_sync::is_ancestor(git, root, parent, local)?
        || git_sync::is_ancestor(git, root, remote, local)?
        || !commits_are_ours(git, root, remote, Some(parent), false, false)?
    {
        return Ok(false);
    }
    let Some((marker, structure, origin)) = driver_recovered_origin(git, root, &[local, remote])?
    else {
        return Ok(false);
    };
    let own_branch = if ss::logins_equal(&structure.main.login, login) {
        Some(structure.main.dev_branch.as_str())
    } else {
        structure
            .participants
            .iter()
            .find(|participant| ss::logins_equal(&participant.login, login))
            .map(|participant| participant.branch.as_str())
    };
    if !origin.compact() || !own_branch.is_some_and(|b| same_branch(b, branch)) {
        return Ok(false);
    }

    let ours = ls_tree_with_modes(git, root, local, paths)?;
    let theirs = ls_tree_with_modes(git, root, remote, paths)?;
    let proofs = recovered_proof_heads(git, root, &structure)?;
    if !proofs.iter().any(|tip| tip == remote) {
        return Ok(false);
    }
    let mut changed = Vec::new();
    for path in ours.keys().chain(theirs.keys()).collect::<BTreeSet<_>>() {
        if ours.get(path) == theirs.get(path) {
            continue;
        }
        if !Path::new(path).starts_with(edit_clocks::CLOCKS_DIR) {
            return Ok(false);
        }
        let Some(old) = shortcuts::read_ledger(git, root, ours.get(path), path)? else {
            return Ok(false);
        };
        let Some(new) = shortcuts::read_ledger(git, root, theirs.get(path), path)? else {
            return Ok(false);
        };
        if old.file != new.file
            || old.format != new.format
            || new.format != edit_clocks::COMPACT_FORMAT_VERSION
            || old.entries.len() != new.entries.len()
            || edit_clocks::compact_ledger_path(&new.file)? != *path
            || !ours.contains_key(&new.file)
            || ours.get(path).map(|node| &node.0) != theirs.get(path).map(|node| &node.0)
        {
            return Ok(false);
        }
        let mut published_src = stamp_src_marker(parent, &new.file);
        published_src.insert(1, '2');
        for (key, entry) in &old.entries {
            let Some(replacement) = new.get(key) else {
                return Ok(false);
            };
            if entry != replacement
                && !(entry.src.starts_with("m:")
                    && replacement.src == published_src
                    && entry.same_decision(replacement))
            {
                return Ok(false);
            }
        }
        changed.push((path, old, new));
    }
    if changed.is_empty() {
        return Ok(false);
    }

    let published_changes = git_bytes(
        git,
        root,
        &[
            "--no-replace-objects",
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "--no-renames",
            "-r",
            "-z",
            parent,
            remote,
        ],
        &[],
    )?;
    // The verified delivery may not hide incoming changes outside this path
    // policy: the candidate deliberately keeps every other local path.
    if split_nul(&published_changes)
        .iter()
        .any(|path| !ours.contains_key(path) || !theirs.contains_key(path))
    {
        return Ok(false);
    }
    let manual_paths = changed
        .iter()
        .map(|(_, old, _)| old.file.clone())
        .collect::<Vec<_>>();
    let authored =
        edit_history::unpublished_manual_edits(git, root, local, &proofs, &manual_paths)?;
    let mut replacements = Vec::new();
    for (path, old, new) in changed {
        for (key, entry) in &old.entries {
            if new.get(key) != Some(entry)
                && !authored
                    .get(&old.file)
                    .is_some_and(|deltas| deltas.iter().any(|delta| delta.get(key) == Some(entry)))
            {
                return Ok(false);
            }
        }
        let (mode, sha) = &theirs[path];
        replacements.push(FileChange {
            rel_path: PathBuf::from(path),
            content: Some(FileContent::Blob {
                sha: sha.clone(),
                mode: mode.clone(),
            }),
        });
    }

    let scope = plumb_pathspec(Role::Contributor, "", paths.iter().any(|p| p == SPECS_DIR));
    let prior = proofs
        .iter()
        .map(|tip| {
            if tip == remote {
                parent.to_owned()
            } else {
                tip.clone()
            }
        })
        .collect::<Vec<_>>();
    verify_recovered_input_with_proofs(
        git,
        root,
        local,
        &marker,
        scope.clone(),
        &structure,
        &origin,
        &prior,
    )?;
    verify_recovered_input_with_proofs(
        git,
        root,
        remote,
        &marker,
        scope.clone(),
        &structure,
        &origin,
        &proofs,
    )?;
    let candidate = git_sync::transport::join_local_with_clocks(
        git,
        root,
        local,
        remote,
        &sync_merge_msg(role, login, upstream),
        (SDH_COMMIT_NAME, SDH_COMMIT_EMAIL),
        &replacements,
    )?;
    verify_recovered_input_with_proofs(
        git, root, &candidate, &marker, scope, &structure, &origin, &proofs,
    )?;
    verify_merge_inputs(git, root, branch, local, upstream, remote)?;
    git_sync::transport::install_current(git, root, branch, local, &candidate)
}

fn repair_checkout_clocks(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    upstream: &str,
    pathspec: &[String],
    login: &str,
) -> Result<bool, String> {
    if shared_paths_dirty(git, root, pathspec)?
        || !foreign_staged_paths(git, root, pathspec)?.is_empty()
    {
        return Ok(false);
    }
    let local = git_sync::rev_parse(git, root, "HEAD")?.ok_or("no local tip")?;
    let incoming = git_sync::rev_parse(git, root, upstream)?.ok_or("no upstream tip")?;
    if git_sync::is_ancestor(git, root, &local, &incoming)? {
        return Ok(false);
    }
    let Some((marker, structure, origin)) =
        driver_recovered_origin(git, root, &[&local, &incoming])?
    else {
        return Ok(false);
    };
    if !origin.compact() {
        return Ok(false);
    }
    let mut scope = plumb_pathspec(
        Role::Contributor,
        "",
        pathspec.iter().any(|p| p == SPECS_DIR),
    );
    scope.retain(|p| !p.starts_with(".sdh/"));
    verify_recovered_input(
        git,
        root,
        &incoming,
        &marker,
        scope.clone(),
        &structure,
        &origin,
    )?;
    let changes = edit_history::local_clock_repair(
        git,
        root,
        &local,
        scope.clone(),
        enrolled_editors(&structure),
        &origin,
    )?;
    let (_, body) = commit_message(login);
    let Some(repaired) = git_sync::commit_files_onto_rev(
        git,
        root,
        &local,
        &changes,
        &format!("{HISTORY_REPAIR_SUBJECT}\n\n{body}"),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )?
    else {
        return Ok(false);
    };
    verify_recovered_input(git, root, &repaired, &marker, scope, &structure, &origin)?;
    verify_merge_inputs(git, root, branch, &local, upstream, &incoming)?;
    git_sync::transport::install_current(git, root, branch, &local, &repaired)
}

fn merge_checked(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    local: &str,
    upstream: &str,
    remote: &str,
    msg: &str,
    corrections: &[FileChange],
    whole_file_resolutions: &BTreeSet<String>,
) -> Result<MergeAttempt, String> {
    verify_merge_inputs(git, root, branch, local, upstream, remote)?;
    let transport = msg.starts_with(TRANSPORT_MERGE_SUBJECT);
    if corrections.is_empty()
        && !transport
        && !req_lanes::changes_checkout_artifact(git, root, local, remote)?
    {
        return git_sync::merge_or_abort_msg(git, root, remote, Some(msg), Some(branch));
    }
    // ort would take the non-base side without invoking the driver. Correct
    // its result tree before committing either parent to the user's branch.
    match git_sync::transport::merge_candidate(
        git,
        root,
        branch,
        local,
        remote,
        msg,
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
        corrections,
        whole_file_resolutions,
    )? {
        git_sync::transport::Candidate::Conflict { files, .. } => {
            Ok(MergeAttempt::Conflict { files })
        }
        git_sync::transport::Candidate::Merged(sha) => {
            if transport && !commits_are_ours(git, root, &sha, Some(remote), true, true)? {
                return Err("the merge would include changes outside the shared transport".into());
            }
            verify_merge_inputs(git, root, branch, local, upstream, remote)?;
            if !git_sync::transport::install_current(git, root, branch, local, &sha)? {
                return Err("branch changed before installing clocked merge".into());
            }
            Ok(MergeAttempt::Merged)
        }
    }
}

// ---------------------------------------------------------------------------
// Phase B
// ---------------------------------------------------------------------------

impl SharedSync {
    /// Phase B: write, commit, push and settle the statuses.
    #[cfg(test)]
    pub fn finish(self, db: &AppDb, git: Option<&GitBinary>) -> SharedOutcome {
        self.finish_inner(db, git, false, None)
    }

    pub(super) fn finish_with_activation(
        self,
        db: &AppDb,
        git: Option<&GitBinary>,
        auto_activate: bool,
    ) -> SharedOutcome {
        self.finish_inner(db, git, auto_activate, None)
    }

    fn finish_inner(
        mut self,
        db: &AppDb,
        git: Option<&GitBinary>,
        auto_activate: bool,
        requested: Option<i64>,
    ) -> SharedOutcome {
        let passes = std::mem::take(&mut self.passes);
        let mut out = SharedOutcome::default();
        for mut pass in passes {
            // T-000243 review (fourth pass): ONE guard hold covers phase B
            // AND the status settlement — a writer that flipped the repo's
            // shared state between the phases (disable / approve / enable /
            // the specs setter) cannot land between the policy work and the
            // status write.
            let guard = specs_policy_guard(pass.repo.id);
            let _guard = guard.lock().unwrap();
            // T-000243 review (sixth pass): settle only when the lifecycle
            // generation this pass's decisions started under is still
            // current. A disable that completed — even one that finished
            // BETWEEN the pass's discovery and its seal — owns the repo's
            // status (including a `push_failed` it is still retrying), and
            // so does an enable or a status-resolution action; a stale pass
            // must not overwrite it. Passes phase B never revalidates (no
            // git, or a pass refused back in phase A) get the same
            // protection here. This is NOT a shared-membership check: a
            // first-discovery `Untrusted` pass or a `retry_disabling` pass
            // legitimately settles onto a repo that is not shared — only a
            // lifecycle that MOVED after the pass's decisions began makes
            // it stale, and the generation sees round trips a state
            // snapshot cannot.
            // T-000243 review (thirteenth pass): the same gate covers PHASE
            // B — a pass whose lifecycle moved (repath, disable, re-enable,
            // approval) between its decisions and now must not commit or
            // push from a checkout it no longer owns. The check and phase
            // B share this one guard hold, so nothing can interleave.
            let mut stale = pass
                .lifecycle_gen
                .is_some_and(|gen| gen != lifecycle_generation(pass.repo.id, &pass.root));
            // T-000243 review (eighteenth pass): a refused pass's generation
            // can be unchanged while the structure it refused has since been
            // repaired and accepted — revalidate the refusal itself under
            // this hold, or an obsolete `shared_untrusted` settles onto a
            // repo whose structure is now valid.
            if !stale && pass.structure_refused.is_some() {
                if let (Some(git), Some(gh)) = (git, pass.repo.github_name.as_deref()) {
                    let pinned = ss::read_shared_import(db, pass.repo.id).pinned_dev_branch;
                    let admins = ss::AdminVerified::load(db);
                    if matches!(
                        ss::discover_structure(git, &pass.root, gh, pinned.as_deref(), &admins),
                        Ok(DiscoverOutcome::Found(_, _))
                    ) {
                        stale = true;
                    }
                }
            }
            if !stale && !pass.halt {
                if let (Some(git), Some(_)) = (git, pass.role) {
                    phase_b_repo(db, git, &mut pass);
                }
            } else if !stale && pass.activation_hold {
                if let Some(git) = git {
                    if let Err(e) = publish_version_during_activation_hold(db, git, &mut pass) {
                        pass.issue(
                            repo_issue(Code::SharedMergeDeferred, &pass.repo)
                                .target(app_version_rel_path(&pass.login))
                                .detail(e),
                        );
                    }
                }
            }
            let activation = if cfg!(test)
                && auto_activate
                && !stale
                && !pass.halt
                && !pass.cancelled
                && pass.fetched
                && pass.net_ok
                && pass.role == Some(Role::Main)
                && pass.notes.is_empty()
                && (pass.issues.is_empty()
                    || pass.activation_residue.is_some()
                        && pass.issues.iter().all(|issue| {
                            issue.target.as_deref().is_some_and(|p| {
                                p == crate::sync::rule_proposals::RULE_PROPOSALS_REL_DIR
                                    || p == CODEX_IGNORE_LINE
                            })
                        }))
                && pass.blocked.is_empty()
                && pass.stale_refused.is_empty()
                && pass.detached_only.is_empty()
                && pass.owner_protocol.is_none()
            {
                pass.lifecycle_gen.zip(pass.structure.as_ref()).and_then(
                    |(generation, structure)| {
                        let dev = &structure.main.dev_branch;
                        if !pass.checked_merges.contains(&dev.to_ascii_lowercase())
                            || structure.participants.iter().any(|p| {
                                !pass.checked_merges.contains(&p.branch.to_ascii_lowercase())
                            })
                        {
                            return None;
                        }
                        let tip =
                            git_sync::rev_parse(git?, &pass.root, &remote_ref(dev)).ok()??;
                        Some((generation, dev, tip))
                    },
                )
            } else {
                None
            };
            let manual = requested == Some(pass.repo.id);
            if manual && activation.is_none() {
                out.requested_activation = Some(
                    if !stale
                        && !pass.cancelled
                        && pass.fetched
                        && pass.net_ok
                        && pass.notes.is_empty()
                        && pass.issues.is_empty()
                        && pass.owner_protocol.is_some()
                    {
                        Ok(ActivationOutcome {
                            commit: None,
                            pushed: false,
                            note: None,
                        })
                    } else {
                        Err("shared branches have not converged on a fresh owner sync".into())
                    },
                );
            }
            let issues = std::mem::take(&mut pass.issues);
            // A presentation filter must not settle the delivery queue. An
            // incomplete replay or a newly published repair needs a new pass.
            let mut retry =
                pass.halt && pass.committed || issues.iter().any(is_rule_delivery_retry);
            out.issues
                .extend(fresh_issues(pass.repo.id, &pass.root, issues));
            if pass.committed {
                let name = pass.repo.display_name();
                if !out.committed.contains(&name) {
                    out.committed.push(name);
                }
            }
            // T-000243 review (third pass): a pass cancelled by phase B's
            // revalidation settles no status — the writer that changed the
            // repo's state under the guard owns it (see `RepoPass::cancelled`).
            // T-000248: a halted pass (unrestored merge) settles none either —
            // its issue already carries the reason.
            if !pass.cancelled && !pass.halt && !stale {
                let from = out.issues.len();
                settle_status(db, &pass, &mut out);
                retry |= out.issues[from..].iter().any(is_rule_delivery_retry);
            }
            out.retry_rule_delivery |= !stale && !pass.cancelled && retry;
            drop(_guard);
            if let (Some(git), Some((generation, dev, tip))) = (git, activation) {
                let result = activate_chronology_checked(
                    db,
                    git,
                    pass.repo.id,
                    (&pass.root, generation, dev, &tip),
                    manual,
                    pass.activation_residue.as_ref(),
                );
                match &result {
                    Ok(result) if result.commit.is_some() => {
                        let name = pass.repo.display_name();
                        if !out.committed.contains(&name) {
                            out.committed.push(name);
                        }
                        if let Some(note) = &result.note {
                            out.issues.push(
                                repo_issue(Code::SharedClockDegraded, &pass.repo)
                                    .target(PROTOCOL_PATH)
                                    .detail(note.clone()),
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(e) => out.issues.push(
                        repo_issue(Code::SharedClockDegraded, &pass.repo)
                            .target(PROTOCOL_PATH)
                            .detail(e.clone()),
                    ),
                }
                if manual {
                    out.requested_activation = Some(result);
                }
            }
        }
        out
    }
}

fn is_rule_delivery_retry(issue: &SyncIssue) -> bool {
    matches!(
        issue.code,
        Code::SharedChronologyDeferred
            | Code::SharedFetchFailed
            | Code::SharedMergeDeferred
            | Code::SharedPushFailed
    )
}

fn settle_status(db: &AppDb, pass: &RepoPass, out: &mut SharedOutcome) {
    let best = pass.notes.iter().min_by_key(|n| n.rank());
    let new = best.map(|n| n.status.as_str());
    let new_detail = best.and_then(|n| n.ui_detail());
    let old_state = db.get_shared_state(pass.repo.id).ok();
    let old = old_state.as_ref().and_then(|s| s.shared_status.clone());
    if old.as_deref() == Some(SharedStatus::NeedsManualMerge.as_str())
        && (new.is_none() || new == Some(SharedStatus::FetchFailed.as_str()))
    {
        let detail = old_state
            .as_ref()
            .and_then(|s| s.shared_status_detail.as_deref())
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
        let warned = detail
            .as_ref()
            .and_then(|d| d.get("branch"))
            .and_then(|b| b.as_str());
        if !pass.fetched
            || warned.is_some_and(|b| !pass.checked_merges.contains(&b.to_ascii_lowercase()))
        {
            if let Some(n) = best {
                out.issues
                    .push(repo_issue(n.status.issue_code(), &pass.repo).detail(&n.detail));
            }
            return;
        }
    }
    // T-000260: a `RemoteFileStale` verdict clears only when the gate
    // actually evaluated the remote this pass (a successful check that
    // flagged nothing, a merge, or a repair). A pass that settled nothing —
    // it errored or deferred before the gate — must not read as "stale
    // gone".
    if new.is_none()
        && old.as_deref() == Some(SharedStatus::RemoteFileStale.as_str())
        && !pass.stale_checked
    {
        return;
    }
    if old.as_deref() == new {
        // The code is the same; its detail may still have moved (another
        // branch, another reason): keep it fresh without announcing again.
        let old_detail = old_state.and_then(|s| s.shared_status_detail);
        if new.is_some() && old_detail != new_detail {
            let _ = db.set_shared_status_with_detail(pass.repo.id, new, new_detail.as_deref());
        }
        // A new network failure still belongs to this run's result, even
        // when the persisted status already shows the same failure.
        if let Some(n) = best.filter(|n| {
            matches!(
                n.status,
                SharedStatus::FetchFailed | SharedStatus::PushFailed
            )
        }) {
            out.issues
                .push(repo_issue(n.status.issue_code(), &pass.repo).detail(&n.detail));
        }
        return;
    }
    let _ = db.set_shared_status_with_detail(pass.repo.id, new, new_detail.as_deref());
    if let Some(n) = best {
        let mut issue = repo_issue(n.status.issue_code(), &pass.repo);
        if !n.detail.is_empty() {
            issue = issue.detail(&n.detail);
        }
        out.issues.push(issue);
    }
}

/// What a plumbed commit may touch: the role's shared files without the managed
/// root files, which are committed on the current branch only.
fn plumb_pathspec(role: Role, login: &str, share_specs: bool) -> Vec<String> {
    shared_pathspec(role, login, share_specs)
        .into_iter()
        .filter(|p| !MANAGED_ROOT_FILES.contains(&p.as_str()))
        .collect()
}

// T-000243 review: a test-only rendezvous inside phase B's policy section —
// fired after the per-repo guard is taken and before the policy is resolved.
// Production never installs one; the concurrency tests use it to interleave
// `set_repo_share_specs` (another thread) with an in-flight phase B without
// relying on timing. The probe is matched by repo id AND repo root (the temp
// dir of the test that installed it), so parallel tests of the same process
// never fire somebody else's rendezvous, and it is consumed by the first pass
// that sees it (later passes of the same test run normally).
//
// T-000243 review (third pass): the registry is a MAP keyed by
// (repo id, repo root), not a single slot — a single `Option` let one test's
// install drop another test's sender wholesale, and a test running in
// parallel (`--test-threads=2`, the default is more) then failed with "the
// probe never fired: Disconnected". An entry whose test has ended is inert:
// its key contains a temp dir that no later pass ever matches.
#[cfg(test)]
struct PhaseBPolicyProbe {
    entered: std::sync::mpsc::Sender<i64>,
    release: std::sync::mpsc::Receiver<i64>,
}

#[cfg(test)]
static PHASE_B_POLICY_PROBES: OnceLock<Mutex<HashMap<(i64, PathBuf), PhaseBPolicyProbe>>> =
    OnceLock::new();

/// Install the rendezvous for the repo at `root`: its phase B sends the repo
/// id on `entered` and then waits for one message on `release` while it holds
/// the per-repo guard. Installing for a key replaces only that key's probe;
/// other tests' probes are untouched.
#[cfg(test)]
fn install_phase_b_policy_probe(
    repo: i64,
    root: &Path,
    entered: std::sync::mpsc::Sender<i64>,
    release: std::sync::mpsc::Receiver<i64>,
) {
    let cell = PHASE_B_POLICY_PROBES.get_or_init(|| Mutex::new(HashMap::new()));
    cell.lock().unwrap().insert(
        (repo, root.to_path_buf()),
        PhaseBPolicyProbe { entered, release },
    );
}

#[cfg(test)]
fn phase_b_policy_probe(repo_id: i64, root: &Path) {
    let cell = PHASE_B_POLICY_PROBES.get_or_init(|| Mutex::new(HashMap::new()));
    // The registry lock is never held while the pass waits for the release.
    let probe = {
        let mut g = cell.lock().unwrap();
        g.remove(&(repo_id, root.to_path_buf()))
    };
    if let Some(p) = probe {
        let _ = p.entered.send(repo_id);
        // The pass holds the per-repo guard while it waits, so whatever the
        // test interleaves here cannot sneak into this section.
        let _ = p.release.recv();
    }
}

// T-000243 review (second pass): the same rendezvous mechanism for the
// managed `.gitignore` RENDER sites — fired right AFTER the file write, while
// the per-repo policy guard is still held (the guard must outlive the write,
// not just the policy read: a render computed with the old policy may not
// land after an OFF save or overwrite a newer OFF render). The concurrency
// tests use it to prove a specs save / phase B cannot interleave between the
// read and the write. Matched by repo id AND repo root, like the phase B
// probe; production never installs one. T-000243 review (third pass): the
// registry is a MAP keyed by (repo id, repo root) for the same
// parallel-tests reason as `PHASE_B_POLICY_PROBES` above.
#[cfg(test)]
struct RenderWriteProbe {
    entered: std::sync::mpsc::Sender<i64>,
    release: std::sync::mpsc::Receiver<i64>,
}

#[cfg(test)]
static RENDER_WRITE_PROBES: OnceLock<Mutex<HashMap<(i64, PathBuf), RenderWriteProbe>>> =
    OnceLock::new();

/// Install the render rendezvous for the repo at `root`: the render sends the
/// repo id on `entered` after it wrote `.gitignore` (still holding the guard)
/// and waits for one message on `release`. Installing for a key replaces only
/// that key's probe; other tests' probes are untouched.
#[cfg(test)]
pub(crate) fn install_render_write_probe(
    repo: i64,
    root: &Path,
    entered: std::sync::mpsc::Sender<i64>,
    release: std::sync::mpsc::Receiver<i64>,
) {
    let cell = RENDER_WRITE_PROBES.get_or_init(|| Mutex::new(HashMap::new()));
    cell.lock().unwrap().insert(
        (repo, root.to_path_buf()),
        RenderWriteProbe { entered, release },
    );
}

/// Fire the installed render probe, if any. Callers call this INSIDE the
/// held policy guard, after the `.gitignore` write.
#[cfg(test)]
pub(crate) fn render_write_probe(repo_id: i64, root: &Path) {
    let cell = RENDER_WRITE_PROBES.get_or_init(|| Mutex::new(HashMap::new()));
    let probe = {
        let mut g = cell.lock().unwrap();
        g.remove(&(repo_id, root.to_path_buf()))
    };
    if let Some(p) = probe {
        let _ = p.entered.send(repo_id);
        // The render still holds the per-repo guard while it waits.
        let _ = p.release.recv();
    }
}

// T-000243 review (eleventh pass): a rendezvous for `retry_disabling`'s
// post-fetch window. The fetch is the retry's last read-only step —
// everything after it mutates (branch refresh, deletion commits, push).
// The probe fires AFTER the fetch and BEFORE the policy guard is taken,
// so a test can land a re-enable exactly in the window the review found:
// the retry must then refuse before its FIRST mutation, not merely before
// the database cleanup. Matched by (repo id, repo root); fires once.
#[cfg(test)]
struct RetryPostFetchProbe {
    entered: std::sync::mpsc::Sender<i64>,
    release: std::sync::mpsc::Receiver<i64>,
}

#[cfg(test)]
static RETRY_POST_FETCH_PROBES: OnceLock<Mutex<HashMap<(i64, PathBuf), RetryPostFetchProbe>>> =
    OnceLock::new();

#[cfg(test)]
fn install_retry_post_fetch_probe(
    repo: i64,
    root: &Path,
    entered: std::sync::mpsc::Sender<i64>,
    release: std::sync::mpsc::Receiver<i64>,
) {
    let cell = RETRY_POST_FETCH_PROBES.get_or_init(|| Mutex::new(HashMap::new()));
    cell.lock().unwrap().insert(
        (repo, root.to_path_buf()),
        RetryPostFetchProbe { entered, release },
    );
}

#[cfg(test)]
fn retry_post_fetch_probe(repo_id: i64, root: &Path) {
    let cell = RETRY_POST_FETCH_PROBES.get_or_init(|| Mutex::new(HashMap::new()));
    let probe = {
        let mut g = cell.lock().unwrap();
        g.remove(&(repo_id, root.to_path_buf()))
    };
    if let Some(p) = probe {
        let _ = p.entered.send(repo_id);
        // The retry has NOT taken the policy guard yet — whatever the test
        // interleaves here completes before the retry's freshness check.
        let _ = p.release.recv();
    }
}

// T-000243 review (twelfth pass): a rendezvous for `after_fetch`'s branch
// section — the fast-forwards and `reset_to_origin` there MUTATE refs, so
// they run under the policy guard gated on the pass's generation. The
// probe fires AFTER the fetch, BEFORE the guard is taken: a test can land
// a whole disable + republish in exactly the window the review found.
// Matched by (repo id, repo root); fires once.
#[cfg(test)]
struct AfterFetchProbe {
    entered: std::sync::mpsc::Sender<i64>,
    release: std::sync::mpsc::Receiver<i64>,
}

/// Sends the rendezvous release on drop: a panicking interleave inside
/// `thread::scope` must still free the parked worker, or the scope's join
/// hangs forever (T-000243 review, fifteenth pass).
#[cfg(test)]
struct ReleaseOnDrop(std::sync::mpsc::Sender<i64>);

#[cfg(test)]
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(1);
    }
}

#[cfg(test)]
static AFTER_FETCH_PROBES: OnceLock<Mutex<HashMap<(i64, PathBuf), AfterFetchProbe>>> =
    OnceLock::new();

#[cfg(test)]
fn install_after_fetch_probe(
    repo: i64,
    root: &Path,
    entered: std::sync::mpsc::Sender<i64>,
    release: std::sync::mpsc::Receiver<i64>,
) {
    let cell = AFTER_FETCH_PROBES.get_or_init(|| Mutex::new(HashMap::new()));
    cell.lock().unwrap().insert(
        (repo, root.to_path_buf()),
        AfterFetchProbe { entered, release },
    );
}

#[cfg(test)]
fn after_fetch_probe(repo_id: i64, root: &Path) {
    let cell = AFTER_FETCH_PROBES.get_or_init(|| Mutex::new(HashMap::new()));
    let probe = {
        let mut g = cell.lock().unwrap();
        g.remove(&(repo_id, root.to_path_buf()))
    };
    if let Some(p) = probe {
        let _ = p.entered.send(repo_id);
        // The pass has NOT taken the policy guard yet — whatever the test
        // interleaves here completes before the freshness check.
        let _ = p.release.recv();
    }
}

/// T-000243 review (third pass): revalidate a phase-A pass under the phase-B
/// guard. The pass was captured before the skeleton writes; a writer of the
/// policy-bearing structure (`approve_join_request`, `disable_shared_mode`,
/// `enable_shared_mode`, the specs setter) may have completed between the
/// phases — serialized by the same guard, but only for its own run. The
/// deferred half therefore re-reads the CURRENT state instead of trusting the
/// snapshot:
///
/// * the shared state from the database: a repo that stopped sharing (the
///   switch-off landed in between) or whose cached role moved CANCELS the
///   whole policy section — no structure publish, no commit, no push of the
///   stale state — and marks the pass so `finish` settles no status from it
///   either (the writer that won owns the repo's state now);
/// * the owner's structure from the WORK TREE: an approval that landed in
///   between wrote its participant there, and `write_main_structure` rebuilds
///   from `existing` — rebuilding from the phase-A snapshot would silently
///   drop the participant and re-publish the stale list. A file that is
///   present but unusable fails closed exactly like phase A (`untrusted`,
///   no policy work this pass). The recipients follow the refreshed
///   structure, so a participant approved in between is plumbed and pushed
///   in this very pass, whenever its branch already exists locally (a fresh
///   participant's branch is still created by the next phase A).
///
/// * a HELPER's structure is re-DISCOVERED, not re-read from the work tree:
///   another SharedSync of this install may have fetched and accepted a
///   NEWER authoritative copy between the phases (its fetch already moved
///   the remote-tracking refs), so the phase-A snapshot may carry a stale
///   ON — or miss a newer refusal — exactly like the owner's work-tree file
///   could. Discovery runs the same `discover_structure` phase A ran,
///   against the pinned / matching origin ref. A structure that derives a
///   DIFFERENT role for this install (approved elsewhere, removed) or is
///   gone entirely CANCELS the pass — the next phase A re-derives
///   everything; a refusal fails closed with the untrusted status, as in
///   phase A.
///
/// Returns `true` when the pass may proceed.
fn revalidate_pass_under_guard(db: &AppDb, git: &GitBinary, pass: &mut RepoPass) -> bool {
    let Some(role) = pass.role else { return false };
    let state = match db.get_shared_state(pass.repo.id) {
        Ok(s) => s,
        Err(_) => {
            pass.cancelled = true;
            return false;
        }
    };
    let role_still = match role {
        Role::Main => state.shared_mode,
        Role::Contributor => {
            !state.shared_mode && state.shared_role.as_deref() == Some("contributor")
        }
        Role::Pending => !state.shared_mode && state.shared_role.as_deref() == Some("pending"),
    };
    if !role_still {
        pass.cancelled = true;
        return false;
    }
    match role {
        Role::Main => {
            let Some(gh) = pass.repo.github_name.clone() else {
                pass.cancelled = true;
                return false;
            };
            match ss::read_structure_file(&pass.root, &gh, &ss::AdminVerified::load(db)) {
                Ok(s) => {
                    pass.structure = s;
                    if let Some(own) = pass.own_branch.clone() {
                        let mut rec = vec![own];
                        if let Some(s) = &pass.structure {
                            rec.extend(s.participants.iter().map(|p| p.branch.clone()));
                        }
                        pass.recipients = clean_recipients(rec);
                    }
                }
                Err(reason) => {
                    pass.note_untrusted(reason);
                    pass.role = None;
                    return false;
                }
            }
        }
        Role::Contributor | Role::Pending => {
            let (Some(gh), Some(_)) = (pass.repo.github_name.clone(), pass.repo.local_path.clone())
            else {
                // Phase A could not have discovered without these either;
                // the snapshot is all there is.
                return true;
            };
            let pinned = ss::read_shared_import(db, pass.repo.id).pinned_dev_branch;
            let admins = ss::AdminVerified::load(db);
            match ss::discover_structure(git, &pass.root, &gh, pinned.as_deref(), &admins) {
                Ok(DiscoverOutcome::Found(s, _)) => {
                    if ss::derive_role(Some(&s), Some(pass.login.as_str())) != Some(role) {
                        pass.cancelled = true;
                        return false;
                    }
                    let main_dev = s.main.dev_branch.clone();
                    pass.structure = Some(s);
                    if let Some(own) = pass.own_branch.clone() {
                        pass.recipients = match role {
                            Role::Contributor => clean_recipients(vec![own, main_dev]),
                            _ => clean_recipients(vec![main_dev]),
                        };
                    }
                }
                Ok(DiscoverOutcome::NotFound) => {
                    pass.cancelled = true;
                    return false;
                }
                Ok(DiscoverOutcome::Untrusted(reason)) | Err(reason) => {
                    pass.note_untrusted(reason);
                    return false;
                }
            }
        }
    }
    true
}

fn phase_b_repo(db: &AppDb, git: &GitBinary, pass: &mut RepoPass) {
    let Some(role) = pass.role else { return };
    // T-000243 review: one coherent policy snapshot for the whole
    // policy-sensitive half of the pass. The CALLER (`SharedSync::finish`)
    // holds the per-repo guard from here to the status settlement — the
    // structure publish (which carries the flag), the `.gitignore`-driven
    // enumeration, the pathspecs and every commit and push of THIS repo —
    // so `set_repo_share_specs` (another thread) is never acknowledged in
    // the middle of it: either this whole section completes under the old
    // flag and the setter applies after it, or the setter lands first and
    // this section reads the new flag. The managed `.gitignore` render of
    // `project_sync` takes the same guard, so a render cannot read a flag
    // that is being written either. The residual window is a render that
    // finished with the old policy just before the setter landed: the file
    // on disk is then stale until the next render, but nothing is committed
    // with it (phase B resolves the policy again under the guard), so it
    // self-heals without ever publishing the wrong files.
    #[cfg(test)]
    phase_b_policy_probe(pass.repo.id, &pass.root);
    // Same guard as phase A, checked again: the repo may have changed since.
    if !repo_ready(git, &pass.root) {
        return;
    }
    // T-000243 review (third pass): REVALIDATE the pass under the guard — a
    // writer of the policy-bearing structure (`approve_join_request`,
    // `disable_shared_mode`, `enable_shared_mode`) may have completed BETWEEN
    // the phases; each of them takes this same guard, but only for its own
    // run, so the phase-A snapshot may not be trusted by the deferred half.
    if !revalidate_pass_under_guard(db, git, pass) || !check_pass_protocol(git, pass) {
        return;
    }
    if pass.require_chronology {
        // The pending helper already published its request in phase A.
        // It has no document authority, but its pending status can settle.
        if role == Role::Pending {
            return;
        }
        if let Err(reason) = maintenance::require_published(db, git, &pass.repo, &pass.root) {
            report_clock_diags(pass, vec![chronology_proof(reason)]);
            return;
        }
    }
    let root = pass.root.clone();
    let login = pass.login.clone();

    if role == Role::Main
        && !pass
            .activation_residue
            .as_ref()
            .is_some_and(|r| r.in_checkout(&root))
    {
        if let Err(e) = require_committed_worktree_marker(git, &root) {
            pass.issue(
                repo_issue(Code::SharedClockDegraded, &pass.repo)
                    .target(PROTOCOL_PATH)
                    .detail(e),
            );
            return;
        }
    }

    match role {
        Role::Main => {
            let written = if pass.own_branch.is_some() {
                write_main_structure(db, git, pass)
            } else {
                Ok(())
            };
            if let Err(e) = written {
                let issue = repo_issue(Code::ManagedFileFailed, &pass.repo)
                    .target(STRUCTURE_REL_PATH)
                    .detail(e);
                pass.issue(issue);
            }
            if let Some(s) = &pass.structure {
                prune_approved_requests(&root, s);
            }
        }
        Role::Pending => {
            if let (Some(own), true) = (pass.own_branch.clone(), pass.structure.is_some()) {
                let req = JoinRequest {
                    login: login.clone(),
                    branch: own,
                };
                if let Err(e) = ss::write_request_if_changed(&root, &req) {
                    let issue = repo_issue(Code::ManagedFileFailed, &pass.repo)
                        .target(REQUESTS_REL_DIR)
                        .detail(e);
                    pass.issue(issue);
                }
            }
        }
        Role::Contributor => {}
    }

    // T-000190: publish this install's app version — written before the
    // recipients check so the same scoped commit carries it, and only on a
    // bytes change so a steady state produces no commit churn. An install
    // without a validated login writes nothing (never a guessed file).
    // T-000262 (D11b): no publish target ⇒ no write — a merge-only install's
    // version file would stay uncommitted forever inside its shared pathspec
    // and deadlock the read-only merge channel on `shared_paths_dirty`.
    if !pass.recipients.is_empty() && ss::is_valid_request_login(&login) {
        if let Err(e) = write_own_app_version(&root, &login) {
            let issue = repo_issue(Code::ManagedFileFailed, &pass.repo)
                .target(APP_VERSIONS_REL_DIR)
                .detail(e);
            pass.issue(issue);
        }
    }

    if pass.recipients.is_empty() {
        return;
    }
    // T-000243: resolved HERE, not carried from phase A — a toggle between the
    // phases must not leave the old `on` in this deferred half of the pass
    // (the owner's setting is read fresh from the database). The per-repo
    // guard taken above makes this read and everything derived from it one
    // coherent snapshot against the setter.
    let share_specs = match effective_share_specs(db, &pass.repo, pass.structure.as_ref()) {
        Ok(v) => v,
        Err(e) => {
            // T-000243 review: a structure that is present but unusable
            // (malformed / untrusted) must not become a guessed `on` — no
            // shared file of this repo is committed this pass and the issue
            // says why. The repo is reported, never silently rendered.
            pass.issue(
                repo_issue(Code::SharedUntrusted, &pass.repo)
                    .target(STRUCTURE_REL_PATH)
                    .detail(e),
            );
            return;
        }
    };
    diagnose_specs_blocking(git, pass, role, share_specs);
    let mut pathspec = shared_pathspec(role, &login, share_specs);
    let mut plumb_spec = plumb_pathspec(role, &login, share_specs);
    // Only activation creates the marker. Deliver its committed owner copy,
    // not a deletion or edit from whichever branch happens to be checked out.
    pathspec.retain(|p| p != PROTOCOL_PATH);
    plumb_spec.retain(|p| p != PROTOCOL_PATH);
    // T-000247 D4b: the codex folder publishes only from a prepared root —
    // stray entries are swept now, and a root whose safety cannot be proven
    // (unresolvable connection set, unsafe path, failed sweep) keeps codex
    // OUT of this pass's commit and plumb paths without blocking anything
    // else. An already-prepared commit from an earlier pass is not touched.
    if share_specs && role == Role::Main {
        let expected = pass
            .repo
            .project_id
            .map(|pid| crate::sync::codex::connected_codex_names(db, pid));
        let prep = match &expected {
            Some(Ok(set)) => crate::sync::codex::prepare_codex_root(&root, Some(set)),
            Some(Err(e)) => crate::sync::codex::prepare_codex_root(&root, None)
                .with_reason_prefix(format!("could not resolve connected codices: {}; ", e)),
            None => crate::sync::codex::prepare_codex_root(&root, None),
        };
        if !prep.safe {
            pathspec.retain(|p| p != CODEX_DIR);
            plumb_spec.retain(|p| p != CODEX_DIR);
            pass.issue(
                repo_issue(Code::ManagedFileFailed, &pass.repo)
                    .target(CODEX_IGNORE_LINE)
                    .detail(format!(
                        "docs/codex/ is excluded from this sync's commits: {}",
                        prep.reason
                            .unwrap_or_else(|| "root not prepared".to_string())
                    )),
            );
        }
    }
    let approved: Vec<String> = match (role, &pass.structure) {
        (Role::Main, Some(s)) => s.participants.iter().map(|p| p.login.clone()).collect(),
        _ => Vec::new(),
    };
    // T-000257: the proposal catalogs behind the skill holds are identical
    // for every branch of this pass — read them once (each read is several
    // git calls: two ref resolves, two tree listings, a blob per file) and
    // derive each branch's held set from the snapshot instead.
    let dev_branch = pass.structure.as_ref().map(|s| s.main.dev_branch.clone());
    let history_context = match dev_branch
        .as_deref()
        .map(|branch| checked_recovered_origin(db, git, &pass.repo, &root, branch))
        .transpose()
    {
        Ok(context) => context.flatten(),
        Err(e) => {
            report_clock_diags(pass, vec![e]);
            return;
        }
    };
    let marker = history_context
        .as_ref()
        .map(|(marker, _, _)| marker.as_str());
    let migrate_clocks = marker.is_some()
        || (pass.net_ok
            && pass.structure.as_ref().is_some_and(|s| {
                git_sync::rev_parse(git, &root, &remote_ref(&s.main.dev_branch))
                    .ok()
                    .flatten()
                    .is_some_and(|tip| {
                        (pass.activation_residue.is_some()
                            || pass.protocol_by_tip.get(&tip).is_some_and(Option::is_some))
                            && clock_migration_allowed(git, &root, &tip, s)
                    })
            }));
    let catalogs = dev_branch
        .as_deref()
        .and_then(|b| load_proposal_snapshot(db, git, &root, b));
    if dev_branch.is_some() && catalogs.is_none() {
        // `None` = the proposal catalogs could not be evaluated: every skill
        // path is held on this pass — and the owner sees why (T-000257).
        pass.issue(
            SyncIssue::lookup(lookup::SKILLS, pass.repo.display_name()).detail(
                "the rule-proposal catalogs on dev could not be read; every skill path is held on this pass",
            ),
        );
    }
    let cur = current_branch(git, &root).ok().flatten();
    let head_born = matches!(git_sync::rev_parse(git, &root, "HEAD"), Ok(Some(_)));
    if !head_born {
        return;
    }
    // T-000274: stamp the work tree's task-file edits into the edit-clock
    // ledgers BEFORE the dirty-set enumeration — the ledger files then ride
    // the same auto-commit as the content (atomic content+clocks rule).
    // Inert pre-activation; from the first v1.25.0 pass the honest times
    // accumulate for the activation baseline to inherit.
    let mut held_clocks = BTreeSet::new();
    if let Some(residue) = pass.activation_residue.as_ref() {
        if let Err(e) = residue.verify(git) {
            pass.issue(
                repo_issue(Code::SharedClockDegraded, &pass.repo)
                    .target(PROTOCOL_PATH)
                    .detail(e),
            );
            return;
        }
        if residue.in_checkout(&root) {
            held_clocks.extend(residue.paths().cloned());
        }
    }
    let writing_checkout = cur
        .as_deref()
        .is_some_and(|c| pass.recipients.iter().any(|b| same_branch(c, b)));
    if marker.is_some() && !writing_checkout {
        if let Err(e) = publish_version_during_activation_hold(db, git, pass) {
            report_clock_diags(pass, vec![e]);
        }
        return;
    }
    if writing_checkout {
        if let Some((marker, structure, origin)) = &history_context {
            let result = git_sync::rev_parse(git, &root, "HEAD").and_then(|head| {
                let head = head.ok_or("HEAD changed before stamping")?;
                verify_recovered_input(
                    git,
                    &root,
                    &head,
                    marker,
                    plumb_pathspec(Role::Contributor, "", pass.share_specs),
                    structure,
                    origin,
                )
            });
            if let Err(e) = result {
                report_clock_diags(pass, vec![e]);
                if let Err(e) = publish_version_during_activation_hold(db, git, pass) {
                    report_clock_diags(pass, vec![e]);
                }
                return;
            }
        }
        let mut diags = Vec::new();
        let protected = (|| {
            let head = git_sync::rev_parse(git, &root, "HEAD")?.ok_or("missing HEAD")?;
            if protocol_blob(git, &root, &head)?.is_none()
                || shared_dirty_paths(git, &root, &[BUGS_REL.into()])?.is_empty()
            {
                return Ok(());
            }
            let old = git_sync::show_file(git, &root, &head, BUGS_REL)?.unwrap_or_default();
            let new = crate::sync::edit_clocks::read_worktree_file(&root, BUGS_REL, None)?
                .unwrap_or_default();
            super::bugs::verify_local_protected_edits(
                db,
                pass.repo.id,
                &String::from_utf8_lossy(&old),
                &String::from_utf8_lossy(&new),
            )
        })();
        if let Err(e) = protected {
            diags.push(format!("{BUGS_REL}: {e}"));
            held_clocks.extend([
                BUGS_REL.into(),
                crate::sync::edit_clocks::ledger_path(BUGS_REL),
            ]);
        }
        let req_fences = match super::local_req_closure::deletion_fences(db, &pass.repo) {
            Ok(fences) => fences,
            Err(e) => {
                report_clock_diags(pass, vec![e]);
                return;
            }
        };
        match stamp_worktree_with_layout(
            git,
            &root,
            &pathspec,
            migrate_clocks,
            marker,
            held_clocks,
            &req_fences,
            &mut diags,
        ) {
            Ok(held) => held_clocks = held,
            Err(e) => {
                pass.issue(repo_issue(Code::AutocommitFailed, &pass.repo).detail(e));
                return;
            }
        }
        report_clock_diags(pass, diags);
    }
    let allowed = if held_clocks.is_empty() {
        active_paths(git, &root, &pathspec)
    } else {
        shared_dirty_paths(git, &root, &pathspec).map(|dirty| {
            dirty
                .into_iter()
                .map(|(p, _)| p)
                .filter(|p| !held_clocks.contains(p))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        })
    };
    let active = match allowed {
        Ok(a) => a,
        Err(e) => {
            let issue = repo_issue(Code::AutocommitFailed, &pass.repo).detail(e);
            pass.issue(issue);
            return;
        }
    };

    let recipients = pass.recipients.clone();
    for b in &recipients {
        if pass.is_blocked(b) {
            continue;
        }
        let is_current = cur.as_deref().is_some_and(|c| same_branch(c, b));
        if is_current {
            // T-000244: markers this branch still tracks leave it as deletions
            // — even with nothing else to commit and with `docs/sdh_skills/`
            // gone from disk (the list is read from HEAD). The same sync
            // subject and identity as every other commit of this pass, so the
            // branch still reads as holding nothing but our own sync commits.
            let markers = match list_markers_in_rev(git, &root, "HEAD") {
                Ok(m) => m,
                Err(e) => {
                    let issue = repo_issue(Code::AutocommitFailed, &pass.repo).detail(e);
                    pass.issue(issue);
                    continue;
                }
            };
            if active.is_empty() && markers.is_empty() {
                continue;
            }
            let paths: Vec<PathBuf> = active.iter().map(PathBuf::from).collect();
            let (subject, body) = commit_message(&login);
            let pre_head = git_sync::rev_parse(git, &root, "HEAD").ok().flatten();
            let outcome = if markers.is_empty() {
                let mut pathspec: Vec<PathBuf> = paths.clone();
                pathspec.extend(exclude_specs(&active).into_iter().map(PathBuf::from));
                commit_paths(
                    git,
                    &root,
                    b,
                    &pathspec,
                    &subject,
                    Some(&body),
                    SDH_COMMIT_NAME,
                    SDH_COMMIT_EMAIL,
                )
            } else {
                // Index-only: the commit is built from HEAD plus the allowed
                // shared paths, minus every marker it holds. A live marker can
                // therefore be deleted but never added or modified.
                commit_paths_index_only(
                    git,
                    &root,
                    b,
                    &paths,
                    &subject,
                    Some(&body),
                    SDH_COMMIT_NAME,
                    SDH_COMMIT_EMAIL,
                )
            };
            match outcome {
                Ok(CommitOutcome::Committed { .. }) => {
                    pass.committed = true;
                    // Our own content: it needs no import (spec R11 step 3).
                    record_own_commit(db, git, &root, pass.repo.id, pre_head.as_deref());
                }
                Ok(_) => {}
                Err(e) => {
                    let issue = repo_issue(Code::AutocommitFailed, &pass.repo).detail(e);
                    pass.issue(issue)
                }
            }
        } else {
            if pass.detached_only.contains(&b.to_ascii_lowercase()) {
                continue;
            }
            // The branch must exist locally (phase A creates it from origin).
            if !matches!(git_sync::rev_parse(git, &root, &local_ref(b)), Ok(Some(_))) {
                continue;
            }
            let held = pending_skill_holds_for(&catalogs, pass, b);
            let mut clock_diags: Vec<String> = Vec::new();
            match plumb_worktree(
                git,
                &root,
                b,
                &plumb_spec,
                &login,
                &approved,
                &held,
                &held_clocks,
                migrate_clocks,
                &mut clock_diags,
            ) {
                Ok(BranchCommit::Committed { .. }) => pass.committed = true,
                Ok(BranchCommit::NothingToCommit) => {}
                Ok(BranchCommit::RefMoved) => {
                    pass.blocked.insert(b.to_ascii_lowercase());
                    pass.issue(
                        repo_issue(Code::SharedMergeDeferred, &pass.repo)
                            .target(b)
                            .detail("recipient changed during publication"),
                    );
                }
                Err(e) => {
                    pass.blocked.insert(b.to_ascii_lowercase());
                    let issue = repo_issue(Code::SharedMergeDeferred, &pass.repo)
                        .target(b)
                        .detail(e);
                    pass.issue(issue)
                }
            }
            report_clock_diags(pass, clock_diags);
        }
    }

    if pass.net_ok {
        push_recipients(
            db,
            git,
            pass,
            cur.as_deref(),
            &plumb_spec,
            &approved,
            &catalogs,
            &held_clocks,
            migrate_clocks,
        );
    }
}

fn write_main_structure(db: &AppDb, git: &GitBinary, pass: &mut RepoPass) -> Result<(), String> {
    let mut built = ss::build_structure(db, pass.repo.id, &pass.login, pass.structure.as_ref())?;
    if pass.require_chronology || built.project.project_type == crate::models::CENTER {
        let tip = git_sync::rev_parse(git, &pass.root, &remote_ref(&built.main.dev_branch))?;
        let published = tip
            .map(|tip| trusted_owner_structure(db, git, &pass.repo, &pass.root, &tip))
            .transpose()?;
        // This path still publishes enrollment and per-repo settings, but
        // cannot originate graph changes or carry a checkout-only pointer.
        let github = pass
            .repo
            .github_name
            .as_deref()
            .ok_or("no bound GitHub repository")?;
        built = super::topology::enrollment_only(built, published, github);
    }
    ss::write_structure_if_changed(&pass.root, &built)?;
    pass.structure = Some(built);
    Ok(())
}

/// Request files of people who are participants by now are leftovers; main
/// removes them (the next commit carries the deletion).
fn prune_approved_requests(root: &Path, s: &ProjectStructure) {
    let dir = root.join(REQUESTS_REL_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        let known = s
            .participants
            .iter()
            .any(|p| ss::logins_equal(&p.login, stem));
        if known && matches!(e.file_type(), Ok(t) if t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Overlay the activation bundle on an already publication-safe candidate.
/// Never attach dev's history or read the worktree. The marker and the union
/// of its ledgers become visible in the same commit, or neither does.
fn activation_delivery(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    marker: &str,
    tip: &str,
    login: &str,
    content_scope: &[String],
    authority: (&str, &ProjectStructure),
) -> Result<String, String> {
    use crate::sync::edit_clocks::{encoded_ledger_path, ledger_path, CLOCKS_DIR};
    if protocol_blob(git, root, tip)?.as_deref() == Some(marker) {
        return Ok(tip.to_string());
    }
    if recovered_marker(git, root, dev)?.as_deref() == Some(marker) {
        return Err(format!(
            "{PROTOCOL_PATH}: v2 delivery requires checked history and content; run SDH sync"
        ));
    }
    let paths = &[CLOCKS_DIR.to_owned()];
    let source = ls_tree_with_modes(git, root, dev, paths)?;
    let target = ls_tree_with_modes(git, root, tip, paths)?;
    // Select the layout before walking individual ledgers: an encoded and
    // a legacy file can describe the same artifact in either sort order.
    let mut source_ledgers = BTreeMap::new();
    let mut recovered = BTreeSet::new();
    for (path, node) in &source {
        if let Some(ledger) = shortcuts::read_ledger(git, root, Some(node), path)? {
            if path_in_specs(&ledger.file, content_scope)
                && !sole_writer(&ledger.file)
                && (kind_for_path(&ledger.file).is_some() || uses_whole_file_clock(&ledger.file))
                && ledger
                    .entries
                    .values()
                    .any(edit_history::is_recovered_entry)
            {
                recovered.insert(ledger.file.clone());
            }
            source_ledgers.insert(path, ledger);
        }
    }
    let mut changes = vec![FileChange {
        rel_path: PROTOCOL_PATH.into(),
        content: Some(FileContent::Blob {
            sha: marker.into(),
            mode: "100644".into(),
        }),
    }];
    let mut paired = BTreeSet::new();
    for path in source.keys().chain(target.keys()).collect::<BTreeSet<_>>() {
        let owner = source_ledgers.get(path);
        let receiver = shortcuts::read_ledger(git, root, target.get(path), path)?;
        for ledger in owner.into_iter().chain(receiver.as_ref()) {
            ledger.require_unfrozen(unix_now())?;
        }
        let Some(owner) = owner else { continue };
        let rel = &owner.file;
        if recovered.contains(rel) && paired.insert(rel.clone()) {
            let now = unix_now();
            let owner =
                committed_ledger(git, root, dev, rel, true)?.expect("validated owner ledger");
            let receiver = committed_ledger(git, root, tip, rel, false)?;
            let union = receiver.map_or_else(|| owner.clone(), |right| owner.merge(&right));
            union.require_unfrozen(now)?;
            let scope = [rel.clone()];
            let from = ls_tree_with_modes(git, root, dev, &scope)?;
            let to = ls_tree_with_modes(git, root, tip, &scope)?;
            let read = |node: Option<&(String, String)>| {
                node.map(|(mode, oid)| {
                    if !matches!(mode.as_str(), "100644" | "100755") {
                        return Err(format!("{rel}: not a regular delivery input"));
                    }
                    cat_blob(git, root, oid)
                })
                .transpose()
            };
            let theirs = read(to.get(rel))?;
            let ours = read(from.get(rel))?;
            if let Some(kind) = kind_for_path(rel) {
                let document = |bytes: Option<&[u8]>| {
                    std::str::from_utf8(bytes.unwrap_or_default())
                        .map(|s| crate::sync::merge_by_id::parse(kind, s))
                        .map_err(|e| format!("{rel}: {e}"))
                };
                if super::heading_occurrences::differs(
                    &document(ours.as_deref())?,
                    &document(theirs.as_deref())?,
                    |key| {
                        union
                            .tombstone(&crate::sync::edit_clocks::header_key(key), now)
                            .is_some()
                    },
                ) {
                    // A one-key journal union cannot deliver a partial
                    // heading deletion. Use the published owner origin
                    // and enrolled history, not a checkout-only marker.
                    let (published_dev, structure) = authority;
                    if protocol_blob(git, root, published_dev)?.as_deref() != Some(marker) {
                        return Err(format!(
                            "{rel}: await published owner activation for occurrence proof"
                        ));
                    }
                    let origin = edit_history::ActivationOrigin::find(
                        git,
                        root,
                        published_dev,
                        marker,
                        &structure.main.login,
                    )?;
                    let tips = structure
                        .participants
                        .iter()
                        .map(|p| {
                            git_sync::rev_parse(git, root, &remote_ref(&p.branch))?.ok_or_else(
                                || format!("{rel}: {} has no fetched occurrence history", p.branch),
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    changes.extend(edit_history::recovery_changes(
                        git,
                        root,
                        tip,
                        tips.into_iter()
                            .chain([published_dev.to_owned(), tip.to_owned()])
                            .collect(),
                        vec![rel.clone(), CLOCKS_DIR.into()],
                        enrolled_editors(structure),
                        false,
                        now,
                        Some(&origin),
                        false,
                    )?);
                    continue;
                }
            }
            let projected = edit_history::RecoveredPath::project(
                rel,
                theirs.as_deref(),
                ours.as_deref()
                    .map(|bytes| Ok(std::borrow::Cow::Borrowed(bytes))),
                &union,
                now,
            )?;
            if projected != theirs {
                let mode = to
                    .get(rel)
                    .or_else(|| from.get(rel))
                    .map_or("100644", |(mode, _)| mode);
                changes.push(FileChange {
                    rel_path: rel.into(),
                    content: projected
                        .map(|bytes| edit_history::committed_bytes(git, root, bytes, mode))
                        .transpose()?,
                });
            }
            let clock = encoded_ledger_path(rel)
                .filter(|clock| source.contains_key(clock))
                .unwrap_or_else(|| ledger_path(rel));
            changes.push(FileChange {
                rel_path: clock.into(),
                content: Some(edit_history::committed_bytes(
                    git,
                    root,
                    union.serialize()?.into_bytes(),
                    "100644",
                )?),
            });
            continue;
        }
        if paired.contains(rel) {
            continue;
        }
        if source.get(path) == target.get(path) {
            continue;
        }
        let content = if let Some(receiver) = receiver {
            if owner.file != receiver.file {
                return Err(format!("{path}: ledger file mismatch"));
            }
            FileContent::Bytes(owner.merge(&receiver).serialize()?.into_bytes())
        } else {
            FileContent::Blob {
                sha: source[path].1.clone(),
                mode: "100644".into(),
            }
        };
        changes.push(FileChange {
            rel_path: PathBuf::from(path),
            content: Some(content),
        });
    }
    let (subject, body) = commit_message(login);
    Ok(git_sync::commit_files_onto_rev(
        git,
        root,
        tip,
        &changes,
        &format!("{subject}\n\n{body}"),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )?
    .unwrap_or_else(|| tip.to_string()))
}

/// Push the recipient branches whose tip origin does not have. A non-current
/// branch that holds anything but our own sync commits is never pushed. The
/// same guard now binds the CURRENT branch too (T-000256): with unpushed user
/// commits on it, the shared state still goes out — as a sync commit built on
/// the remote tip and pushed without the local ref, so the user's work stays
/// local until the user's own push.
fn push_recipients(
    db: &AppDb,
    git: &GitBinary,
    pass: &mut RepoPass,
    cur: Option<&str>,
    plumb_spec: &[String],
    approved: &[String],
    catalogs: &Option<ProposalSnapshot>,
    held_clocks: &BTreeSet<String>,
    migrate_clocks: bool,
) {
    let root = pass.root.clone();
    let req_fences = match super::local_req_closure::deletion_fences(db, &pass.repo) {
        Ok(fences) => fences,
        Err(e) => {
            report_clock_diags(pass, vec![e]);
            return;
        }
    };
    let mut onto_remote: Vec<(String, String)> = Vec::new();
    let mut fetched_tips = HashMap::new();
    let authority = if pass.role == Some(Role::Main) && pass.owner_protocol.is_some() {
        let verify = || -> Result<_, String> {
            let local = pass
                .structure
                .as_ref()
                .ok_or("no trusted owner structure")?;
            let dev = git_sync::rev_parse(git, &root, &remote_ref(&local.main.dev_branch))?
                .ok_or("the fetched owner branch is absent")?;
            let trusted = fetched_activation_owner(db, git, &pass.repo, &root, &dev)?;
            if trusted.main != local.main || !ss::logins_equal(&trusted.main.login, &pass.login) {
                return Err("the owner identity or branch changed before publication".into());
            }
            Ok((dev, trusted))
        };
        match verify() {
            Ok(binding) => Some(binding),
            Err(e) => {
                pass.issue(
                    repo_issue(Code::SharedClockDegraded, &pass.repo)
                        .target(PROTOCOL_PATH)
                        .detail(e),
                );
                return;
            }
        }
    } else {
        None
    };
    for b in pass.recipients.clone() {
        let is_current = cur.is_some_and(|c| same_branch(c, &b));
        if pass.is_blocked(&b) {
            continue;
        }
        let Ok(Some(local)) = git_sync::rev_parse(git, &root, &local_ref(&b)) else {
            continue;
        };
        let remote = match git_sync::rev_parse(git, &root, &remote_ref(&b)) {
            Ok(remote) => remote,
            Err(e) => {
                pass.issue(
                    repo_issue(Code::AutocommitFailed, &pass.repo)
                        .target(&b)
                        .detail(e),
                );
                continue;
            }
        };
        if remote.is_none() && pass.missing_published_dev.as_deref() == Some(&b) {
            continue;
        }
        fetched_tips.insert(b.clone(), remote.clone());
        if remote.as_deref() == Some(local.as_str()) {
            if pass.owner_protocol.is_some() {
                onto_remote.push((b, local));
            }
            continue;
        }
        // T-000260/D5b-repair: a recipient whose remote tip the stale gate
        // refused is NEVER pushed the branch (non-ff → Merge button →
        // bypass). The shared content is republished as a detached commit on
        // the remote tip instead — the remote absorbs our fresh bytes
        // without force-push and without losing its unrelated commits.
        if pass.stale_refused.contains(&b.to_ascii_lowercase()) {
            if let Some(remote) = remote.as_deref() {
                let held = pending_skill_holds_for(catalogs, pass, &b);
                let mut clock_diags: Vec<String> = Vec::new();
                match shared_commit_on_tip_with_layout(
                    git,
                    &root,
                    &local,
                    remote,
                    &pass.login,
                    plumb_spec,
                    approved,
                    &held,
                    migrate_clocks,
                    &mut clock_diags,
                    None,
                    false,
                ) {
                    Ok(Some(sha)) => onto_remote.push((b.clone(), sha)),
                    Ok(None)
                        if pass.owner_protocol.is_some() || req_fences.paths().next().is_some() =>
                    {
                        onto_remote.push((b.clone(), remote.to_owned()))
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let issue = repo_issue(Code::AutocommitFailed, &pass.repo).detail(e);
                        pass.issue(issue)
                    }
                }
                report_clock_diags(pass, clock_diags);
            }
            continue;
        }
        let history = match classify_local_commits(
            git,
            &root,
            &local,
            remote.as_deref(),
            true,
            pass.role == Some(Role::Main),
            true,
        ) {
            Ok(history) => history,
            Err(e) => {
                pass.issue(
                    repo_issue(Code::AutocommitFailed, &pass.repo)
                        .target(&b)
                        .detail(e),
                );
                continue;
            }
        };
        // Phase A can defer a safe merge while the checkout is dirty.
        // Phase B may publish its edits, but not the still-divergent ref.
        let fast_forward = match remote.as_deref() {
            None => true,
            Some(tip) => match git_sync::is_ancestor(git, &root, tip, &local) {
                Ok(ff) => ff,
                Err(e) => {
                    pass.issue(
                        repo_issue(Code::AutocommitFailed, &pass.repo)
                            .target(&b)
                            .detail(e),
                    );
                    continue;
                }
            },
        };
        if !matches!(history, LocalCommits::Owned)
            || !fast_forward
            || pass.detached_only.contains(&b.to_ascii_lowercase())
        {
            if let Some(remote) = remote.as_deref() {
                // T-000256: republish the shared paths on the remote tip.
                // `remote` absent (a never-pushed branch) defers silently —
                // an orphan remote branch would only fork the history.
                let held = pending_skill_holds_for(catalogs, pass, &b);
                let mut clock_diags: Vec<String> = Vec::new();
                let source = if !is_current {
                    // The same worktree plan as ordinary phase B, without
                    // moving the recipient ref that holds the user's work.
                    match worktree_commit_on_tip(
                        git,
                        &root,
                        &local,
                        plumb_spec,
                        &pass.login,
                        approved,
                        &held,
                        held_clocks,
                        migrate_clocks,
                        &mut clock_diags,
                    ) {
                        Ok(tip) => tip.unwrap_or(local),
                        Err(e) => {
                            pass.issue(
                                repo_issue(Code::AutocommitFailed, &pass.repo)
                                    .target(&b)
                                    .detail(e),
                            );
                            continue;
                        }
                    }
                } else {
                    local
                };
                match shared_commit_on_tip_with_layout(
                    git,
                    &root,
                    &source,
                    remote,
                    &pass.login,
                    plumb_spec,
                    approved,
                    &held,
                    migrate_clocks,
                    &mut clock_diags,
                    match &history {
                        LocalCommits::IncludesParkedJoin(parked) => {
                            pass.structure.as_ref().map(|structure| (parked, structure))
                        }
                        _ => None,
                    },
                    is_current
                        && pass
                            .own_branch
                            .as_deref()
                            .is_some_and(|own| same_branch(own, &b)),
                ) {
                    Ok(Some(sha)) => onto_remote.push((b.clone(), sha)),
                    Ok(None) if pass.owner_protocol.is_some() => {
                        onto_remote.push((b.clone(), remote.to_owned()))
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let issue = repo_issue(Code::AutocommitFailed, &pass.repo).detail(e);
                        pass.issue(issue)
                    }
                }
                report_clock_diags(pass, clock_diags);
            }
            continue;
        }
        onto_remote.push((b, local));
    }
    if let Some((dev_tip, marker)) = pass.owner_protocol.clone() {
        onto_remote = onto_remote
            .into_iter()
            .filter_map(|(branch, tip)| {
                let planned = (|| {
                    let (published_dev, structure) =
                        authority.as_ref().ok_or("no verified owner authority")?;
                    let candidate = activation_delivery(
                        git,
                        &root,
                        &dev_tip,
                        &marker,
                        &tip,
                        &pass.login,
                        plumb_spec,
                        (published_dev, structure),
                    )?;
                    Ok::<_, String>(
                        (fetched_tips[&branch].as_deref() != Some(&candidate)).then_some(candidate),
                    )
                })();
                match planned {
                    Ok(candidate) => candidate.map(|c| (branch, c)),
                    Err(e) => {
                        pass.issue(
                            repo_issue(Code::ManagedFileFailed, &pass.repo)
                                .target(PROTOCOL_PATH)
                                .detail(e),
                        );
                        None
                    }
                }
            })
            .collect();
    }
    if onto_remote.is_empty() {
        return;
    }
    if pass.role != Some(Role::Main) {
        if let Some(dev) = pass.structure.as_ref().map(|s| s.main.dev_branch.clone()) {
            onto_remote.retain(|(branch, candidate)| {
                if branch != &dev {
                    return true;
                }
                let unchanged = fetched_tips[branch].as_deref().is_some_and(|before| {
                    [STRUCTURE_REL_PATH, super::topology::PATH]
                        .iter()
                        .all(|path| {
                            match (
                                git_sync::blob_sha_at(git, &root, before, path),
                                git_sync::blob_sha_at(git, &root, candidate, path),
                            ) {
                                (Ok(old), Ok(new)) => old == new,
                                _ => false,
                            }
                        })
                });
                if !unchanged {
                    pass.issue(
                        repo_issue(Code::ManagedFileFailed, &pass.repo)
                            .target(super::topology::PATH)
                            .detail("contributor candidate would change owner structure"),
                    );
                }
                unchanged
            });
        }
    }
    if req_fences.paths().next().is_some() {
        for (branch, tip) in &mut onto_remote {
            match project_pending_req_deletions(db, git, pass, tip, &req_fences, held_clocks) {
                Ok(Some(candidate)) => *tip = candidate,
                Ok(None) => {}
                Err(e) => {
                    let issue = repo_issue(Code::SharedClockDegraded, &pass.repo)
                        .target(branch.as_str())
                        .detail(e);
                    pass.issue(issue);
                }
            }
        }
    }
    if onto_remote.is_empty() {
        return;
    }
    let account = super::topology::remote_req::rule_proposal_account(db);
    onto_remote.retain_mut(|(branch, tip)| {
        match project_new_rule_receipts(db, git, pass, fetched_tips[branch].as_deref(), tip) {
            Ok(Some(projected)) => {
                *tip = projected;
                true
            }
            Ok(None) => false,
            Err(error) => {
                eprintln!("[rule-proposals] {}: {error}", pass.repo.id);
                false
            }
        }
    });
    if onto_remote.is_empty() {
        return;
    }
    if !net_slot(NetKind::Push, pass.repo.id, &root, min_net_interval()) && !pass.force_push_slot {
        return;
    }
    {
        let refs: Vec<(&str, &str, Option<&str>)> = onto_remote
            .iter()
            .map(|(b, s)| (s.as_str(), b.as_str(), fetched_tips[b].as_deref()))
            .collect();
        let pushed = if pass.role == Some(Role::Main) {
            push_owner_tips(db, git, &root, &refs, &account)
        } else {
            git_sync::push_refs_checked(git, &root, REMOTE, &refs)
        };
        match pushed {
            Err(e) => {
                if e.kind == git_sync::NetErrorKind::Auth {
                    if let Some(dev) = pass.structure.as_ref().map(|s| s.main.dev_branch.as_str()) {
                        mark_receipts_blocked(db, pass, dev);
                    }
                }
                pass.note(SharedStatus::PushFailed, e.to_string());
            }
            Ok(results) => {
                for (branch, outcome) in results {
                    match outcome {
                        PushOutcome::Pushed | PushOutcome::UpToDate => {}
                        // The remote tip moved since the fetch: nothing was
                        // published, the next sync rebuilds the commit.
                        PushOutcome::RejectedNonFastForward => pass.issue(
                            repo_issue(Code::SharedMergeDeferred, &pass.repo)
                                .target(&branch)
                                .detail("origin moved; fetch and retry on the next pass"),
                        ),
                        PushOutcome::RejectedProtected(m) => {
                            pass.note_push_rejected(&branch, m);
                            mark_receipts_blocked(db, pass, &branch);
                        }
                        PushOutcome::RejectedOther(m) => {
                            pass.note(SharedStatus::PushFailed, m);
                            mark_receipts_blocked(db, pass, &branch);
                        }
                    }
                }
            }
        }
    }
}

fn push_owner_tips(
    db: &AppDb,
    git: &GitBinary,
    root: &Path,
    refs: &[(&str, &str, Option<&str>)],
    account: &Option<(String, String)>,
) -> Result<Vec<(String, PushOutcome)>, git_sync::NetError> {
    git_sync::push_refs_checked_at_spawn(git, root, REMOTE, refs, &mut |cmd| {
        let conn = db.conn.lock().unwrap();
        if &super::topology::remote_req::rule_proposal_account_on(&conn) != account {
            return Err("GitHub account changed before publication".into());
        }
        cmd.spawn().map_err(|e| e.to_string())
    })
    .map_err(|(_, err)| err)
}

/// A legacy receipt can already be in the unpublished branch history; check
/// the final tree, not just the newly planned paths or the SQLite status.
fn project_new_rule_receipts(
    db: &AppDb,
    git: &GitBinary,
    pass: &RepoPass,
    before: Option<&str>,
    candidate: &str,
) -> Result<Option<String>, String> {
    if pass.role != Some(Role::Main) {
        return Ok(Some(candidate.into()));
    }
    let Some(before) = before else {
        return if ls_tree(
            git,
            &pass.root,
            candidate,
            &[rp::RULE_DECISIONS_REL_DIR.into()],
        )?
        .is_empty()
        {
            Ok(Some(candidate.into()))
        } else {
            Err("cannot project decisions without a fetched destination".into())
        };
    };
    let changed = git_bytes(
        git,
        &pass.root,
        &[
            "diff",
            "--name-only",
            "--diff-filter=AM",
            "--no-renames",
            "-z",
            before,
            candidate,
            "--",
            rp::RULE_DECISIONS_REL_DIR,
        ],
        &[],
    )?;
    if changed.is_empty() {
        return Ok(Some(candidate.into()));
    }
    let scope = pass
        .structure
        .as_ref()
        .ok_or("no owner binding for decision publication")?;
    let origin = git_sync::rev_parse(git, &pass.root, &remote_ref(&scope.main.dev_branch))?;
    let owner = verified_rule_owner(
        db,
        git,
        &pass.repo,
        &pass.root,
        &scope.main.dev_branch,
        origin.as_deref(),
    )
    .ok_or("owner not confirmed for decision publication")?;
    let mut withheld = HashSet::new();
    for path in split_nul(&changed) {
        let raw = git_sync::show_file_capped(git, &pass.root, candidate, &path, 64 * 1024)?
            .ok_or("candidate receipt missing")?;
        if let Some(origin) = origin.as_deref() {
            if git_sync::show_file_capped(git, &pass.root, origin, &path, 64 * 1024)?.as_ref()
                == Some(&raw)
            {
                continue;
            }
        }
        let ready = (|| -> Result<bool, String> {
            let receipt: crate::models::RuleDecisionFile =
                serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            if !ss::logins_equal(&receipt.decided_by, &owner) {
                return Ok(false);
            }
            let Some(row) = db
                .get_rule_acceptance(
                    pass.repo.id,
                    &receipt.rule,
                    &receipt.login,
                    &receipt.decided_rev,
                )
                .map_err(|e| e.to_string())?
            else {
                return Ok(false);
            };
            if !matches!(row.status.as_str(), "applied" | "rendered")
                || row.receipt_json.as_bytes() != raw
                || !db
                    .rule_acceptance_matches_binding(
                        &row,
                        &pass.root.to_string_lossy(),
                        pass.repo.github_name.as_deref().unwrap_or_default(),
                        &scope.main.dev_branch,
                    )
                    .map_err(|e| e.to_string())?
            {
                return Ok(false);
            }
            if receipt.action == crate::models::decision_action::REJECT {
                return Ok(true);
            }
            let current = db
                .get_template_file("_global", &format!("skill.{}.md.tmpl", row.rule))
                .map_err(|e| e.to_string())?;
            Ok(current.is_some_and(|t| t.content == row.proposal_text)
                && decision_rule_matches(git, &pass.root, candidate, &row)?)
        })()?;
        if !ready {
            withheld.insert(path);
        }
    }
    if withheld.is_empty() {
        return Ok(Some(candidate.into()));
    }
    // Rebuild the tip on the fetched base without the legacy artifacts.
    // Neither the unsafe ancestor nor its worktree paths are published.
    let diff = git_bytes(
        git,
        &pass.root,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            before,
            candidate,
        ],
        &[],
    )?;
    let paths: Vec<_> = split_nul(&diff)
        .into_iter()
        .filter(|p| !withheld.contains(p))
        .collect();
    let tree = ls_tree_with_modes(git, &pass.root, candidate, &paths)?;
    let mut writes = Vec::new();
    for path in paths {
        let content = tree.get(&path).map(|(mode, sha)| FileContent::Blob {
            sha: sha.clone(),
            mode: mode.clone(),
        });
        if content.is_none() && git_sync::blob_sha_at(git, &pass.root, candidate, &path)?.is_some()
        {
            return Err("cannot safely project a non-file tree entry".into());
        }
        writes.push(FileChange {
            rel_path: path.into(),
            content,
        });
    }
    let (subject, body) = commit_message(&owner);
    git_sync::commit_files_onto_rev(
        git,
        &pass.root,
        before,
        &writes,
        &format!("{subject}\n\n{body}"),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
}

/// A legacy/unified copy can exist only on another branch. Absence in
/// the checkout is not intent and produces no ordinary worktree delta.
/// Project the persisted close onto an *already checked* push candidate,
/// only against the old, bound value. A direct paired delta uses that
/// candidate as its stamp parent so it remains verifiable after restart.
fn project_pending_req_deletions(
    db: &AppDb,
    git: &GitBinary,
    pass: &RepoPass,
    candidate: &str,
    fences: &super::local_req_closure::DeletionFences,
    held: &BTreeSet<String>,
) -> Result<Option<String>, String> {
    use crate::sync::edit_clocks::{compact_ledger_path, encoded_ledger_path, ledger_path};
    let mut files = BTreeSet::new();
    for path in fences.paths() {
        let Some(body) = super::local_req_closure::body_for_copy(path) else {
            continue;
        };
        if held.contains(path) || held.contains(&body) {
            continue;
        }
        // Never use this detached path to bypass a dirty/staged checkout
        // fence or to overwrite a local reopening of the same exchange.
        edit_clocks::check_clock_parents(&pass.root, path)?;
        if edit_clocks::read_worktree_file(&pass.root, path, Some(edit_clocks::MAX_BYTES))?
            .is_some()
            || edit_clocks::read_worktree_file(&pass.root, &body, Some(edit_clocks::MAX_BYTES))?
                .is_some()
        {
            continue;
        }
        if git_sync::blob_sha_at(git, &pass.root, candidate, path)?.is_some() {
            files.insert(path.clone());
        }
    }
    if files.is_empty() {
        return Ok(None);
    }
    let published = maintenance::require_published_at(db, git, &pass.repo, &pass.root, candidate)?;
    let scope = files
        .iter()
        .cloned()
        .chain(
            files
                .iter()
                .filter_map(|p| super::local_req_closure::body_for_copy(p)),
        )
        .collect::<BTreeSet<_>>();
    verify_recovered_input_with_proofs(
        git,
        &pass.root,
        candidate,
        &published.marker,
        scope.into_iter().collect(),
        &published.structure,
        &published.origin,
        &published.heads,
    )?;
    let compact = published.origin.compact();
    let mut changes = Vec::new();
    for path in files {
        let (blob, ledger) = pinned_mirror_file(git, &pass.root, candidate, &path)?;
        let (Some(_), Some(mut ledger)) = (blob, ledger) else {
            continue;
        };
        let body = super::local_req_closure::body_for_copy(&path).expect("validated REQ path");
        let body_ledger = if body == path {
            None
        } else {
            pinned_mirror_file(git, &pass.root, candidate, &body)?.1
        };
        let prior = ledger.get(edit_clocks::FILE_KEY);
        let body_clock = if body == path {
            prior
        } else {
            body_ledger
                .as_ref()
                .and_then(|l| l.get(edit_clocks::FILE_KEY))
        };
        let Ok(Some(t)) = fences.for_path(&path, prior, body_clock) else {
            continue;
        };
        let mut src = stamp_src_marker(candidate, &path);
        src.insert(1, '2');
        ledger.stamp(
            edit_clocks::FILE_KEY,
            edit_clocks::ClockEntry {
                t,
                src,
                h: String::new(),
                del: true,
            },
        );
        let clock = if compact {
            compact_ledger_path(&path)?
        } else if let Some(encoded) = encoded_ledger_path(&path).filter(|p| {
            git_sync::blob_sha_at(git, &pass.root, candidate, p)
                .ok()
                .flatten()
                .is_some()
        }) {
            encoded
        } else {
            ledger_path(&path)
        };
        changes.push(FileChange {
            rel_path: path.into(),
            content: None,
        });
        changes.push(FileChange {
            rel_path: clock.into(),
            content: Some(edit_history::committed_bytes(
                git,
                &pass.root,
                ledger.serialize()?.into_bytes(),
                "100644",
            )?),
        });
    }
    let (subject, body) = commit_message(&pass.login);
    git_sync::commit_files_onto_rev(
        git,
        &pass.root,
        candidate,
        &changes,
        &format!("{subject}\n\n{body}"),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
}

/// T-000256/T-000257: the shared paths of `local` republished as a sync
/// commit on `remote`'s tip — the publishable half of a current branch that
/// also carries the user's own unpushed commits. The same three-way planner
/// as `plumb_into_branch` decides every path off `merge-base(local, remote)`:
/// a remote-only file our side never held is KEPT (absence in our tree is
/// not a retraction — this is what killed the inbox ping-pong), a stale copy
/// of ours is not resurrected over newer foreign work, task files merge by
/// id, and our version travels as its existing blob, never re-filtered.
/// `Ok(None)` when no shared path differs: the local sync commit then simply
/// waits for the user's own push. Markers never travel, whatever a commit
/// put on the branch.
#[cfg(test)]
fn shared_commit_on_tip(
    git: &GitBinary,
    root: &Path,
    local: &str,
    remote: &str,
    login: &str,
    pathspec: &[String],
    approved: &[String],
    held_skills: &Option<BTreeSet<String>>,
    clock_diags: &mut Vec<String>,
) -> Result<Option<String>, String> {
    shared_commit_on_tip_with_layout(
        git,
        root,
        local,
        remote,
        login,
        pathspec,
        approved,
        held_skills,
        false,
        clock_diags,
        None,
        false,
    )
}

/// A checked detached delivery cannot carry a manual stamp whose author
/// commit contains private paths. Rebind the exact selected delta to this
/// authorized writer's published parent, retaining the original edit time.
fn rebind_detached_manual_edits(
    git: &GitBinary,
    root: &Path,
    local: &str,
    remote: &str,
    published: &[String],
    changes: &mut [FileChange],
) -> Result<bool, String> {
    use crate::sync::edit_clocks::{ClockLedger, CLOCKS_DIR};
    let paths = changes
        .iter()
        .filter_map(|change| change.rel_path.to_str())
        .filter(|path| !path.starts_with(".sdh/"))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let manual = edit_history::unpublished_manual_edits(git, root, local, published, &paths)?;
    let mut rebound_any = false;
    for i in 0..changes.len() {
        let Some(clock) = changes[i].rel_path.to_str() else {
            continue;
        };
        if !Path::new(clock).starts_with(CLOCKS_DIR) {
            continue;
        }
        let Some(FileContent::Bytes(bytes)) = &changes[i].content else {
            continue;
        };
        let mut planned = ClockLedger::parse_at(bytes, clock)?;
        if !planned
            .entries
            .values()
            .any(|entry| edit_history::is_recovered_entry(entry))
        {
            continue;
        }
        let rel = &planned.file;
        let Some(edits) = manual.get(rel) else {
            continue;
        };
        let Some(doc) = changes
            .iter()
            .find(|change| change.rel_path == Path::new(rel))
        else {
            continue;
        };
        let Some(source) = committed_ledger(git, root, local, rel, false)? else {
            continue;
        };
        let known = published
            .iter()
            .map(|tip| committed_ledger(git, root, tip, rel, false))
            .collect::<Result<Vec<_>, _>>()?;
        let before = git_sync::show_file(git, root, remote, rel)?;
        let after = match &doc.content {
            Some(FileContent::Bytes(bytes)) => Some(bytes.clone()),
            Some(FileContent::Blob { sha, .. }) => Some(cat_blob(git, root, sha)?),
            None => None,
        };
        let delta = crate::sync::clock_stamp::committed_edit_delta(
            rel,
            before.as_deref(),
            after.as_deref(),
            (b"", b""),
            0,
        )?;
        let mut binding = stamp_src_marker(remote, rel);
        binding.insert(1, '2');
        let mut rebound = false;
        for (key, entry) in &mut planned.entries {
            if entry.src.starts_with("m:")
                && source.get(key) == Some(entry)
                && edits.iter().any(|edit| edit.get(key) == Some(entry))
                && !known
                    .iter()
                    .flatten()
                    .any(|ledger| ledger.get(key) == Some(entry))
                && delta.get(key).is_some_and(|edit| {
                    (edit.h.as_str(), edit.del) == (entry.h.as_str(), entry.del)
                })
            {
                entry.src.clone_from(&binding);
                rebound = true;
            }
        }
        if rebound {
            changes[i].content = Some(FileContent::Bytes(planned.serialize()?.into_bytes()));
            rebound_any = true;
        }
    }
    Ok(rebound_any)
}

fn shared_commit_on_tip_with_layout(
    git: &GitBinary,
    root: &Path,
    local: &str,
    remote: &str,
    login: &str,
    pathspec: &[String],
    approved: &[String],
    held_skills: &Option<BTreeSet<String>>,
    migrate_clocks: bool,
    clock_diags: &mut Vec<String>,
    parked: Option<(&ParkedJoin, &ProjectStructure)>,
    detached_own_branch: bool,
) -> Result<Option<String>, String> {
    let l = ls_tree_with_modes(git, root, local, pathspec)?;
    let r = ls_tree(git, root, remote, pathspec)?;
    let base_rev = git_sync::merge_base(git, root, local, remote)?;
    let base_tree = match &base_rev {
        Some(b) => ls_tree(git, root, b, pathspec)?,
        None => BTreeMap::new(),
    };
    let ctx = SharedPlan {
        ours: OursSide::Tree(&l),
        ours_rev: local,
        theirs_rev: remote,
        theirs: &r,
        base: &base_tree,
        has_merge_base: base_rev.is_some(),
        approved,
        held_skills,
        held_clocks: &BTreeSet::new(),
        migrate_clocks,
    };
    let mut changes = shared_plan_changes(git, root, &ctx, clock_diags)?;
    // T-000244: markers the remote branch still tracks leave it as deletions,
    // same as in `plumb_into_branch`.
    for path in ls_tree(git, root, remote, &[SKILLS_DIR.to_string()])?
        .keys()
        .filter(|p| is_excluded_file(p))
    {
        changes.push(FileChange {
            rel_path: PathBuf::from(path),
            content: None,
        });
    }
    if changes.is_empty() {
        return Ok(None);
    }
    let origin = if parked.is_some() || detached_own_branch {
        driver_recovered_origin(git, root, &[local, remote])?
    } else {
        None
    };
    let mut proofs = if let Some((parked, enrolled)) = parked {
        let epoch = match &origin {
            Some((marker, structure, _)) => Some((marker.clone(), structure, true)),
            None => protocol_at(git, root, remote)?
                .filter(|(_, protocol)| protocol.chronology == edit_clocks::CHRONOLOGY_VERSION)
                .map(|(marker, _)| (marker, enrolled, false)),
        };
        if let Some((marker, structure, recovered)) = epoch {
            let proofs = recovered_proof_heads(git, root, structure)?;
            rebind_parked_primaries(
                git,
                root,
                remote,
                &marker,
                recovered,
                login,
                parked,
                &proofs,
                &mut changes,
            )?;
            proofs
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let mut verify_detached = parked.is_some();
    if let Some((marker, structure, activation)) = &origin {
        if detached_own_branch && activation.compact() {
            if proofs.is_empty() {
                proofs = recovered_proof_heads(git, root, structure)?;
            }
            if !proofs.iter().any(|tip| tip == remote) {
                return Err("detached manual edits need a pinned enrolled destination".into());
            }
            if rebind_detached_manual_edits(git, root, local, remote, &proofs, &mut changes)? {
                verify_recovered_input_with_proofs(
                    git,
                    root,
                    local,
                    marker,
                    pathspec.to_vec(),
                    structure,
                    activation,
                    &proofs,
                )?;
                verify_detached = true;
            }
        }
    }
    let (subject, body) = commit_message(login);
    let commit = git_sync::commit_files_onto_rev(
        git,
        root,
        remote,
        &changes,
        &format!("{}\n\n{}", subject, body),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )?;
    if let (true, Some(sha), Some((marker, structure, origin))) = (verify_detached, &commit, origin)
    {
        // Do not publish a result whose proof was only reachable from the
        // parked branch. A hold leaves the original commit and checkout intact.
        verify_recovered_input_with_proofs(
            git,
            root,
            sha,
            &marker,
            pathspec.to_vec(),
            &structure,
            &origin,
            &proofs,
        )?;
    }
    Ok(commit)
}

/// The login a shared branch belongs to: the dev branch is the owner's, a
/// participant branch maps through the structure, and anything else this
/// install plumbs or republishes is its own.
fn branch_owner_login(pass: &RepoPass, branch: &str) -> String {
    if let Some(s) = pass.structure.as_ref() {
        if same_branch(branch, &s.main.dev_branch) {
            return s.main.login.clone();
        }
        if let Some(p) = s
            .participants
            .iter()
            .find(|p| same_branch(branch, &p.branch))
        {
            return p.login.clone();
        }
    }
    pass.login.clone()
}

/// A parsed-proposal catalog of one rev: file name → (blob sha, wire file).
pub(crate) type ProposalMap = BTreeMap<String, (String, RuleProposalFile)>;
/// A parsed-receipt catalog of one rev: file name → (blob sha, wire file).
pub(crate) type DecisionMap = BTreeMap<String, (String, crate::models::RuleDecisionFile)>;

/// One proposal file folded across the observed revs (T-000261/D6): the
/// EFFECTIVE wire version plus the alias set of blob shas that carry its
/// canonical content — `decided_rev` resolves against this set only — and
/// every sha the file was ever seen under (visibility only, never
/// resolves: a receipt for an older revision must not close a newer one).
#[derive(Debug, Clone)]
pub(crate) struct UnionProposal {
    pub proposal: RuleProposalFile,
    /// Blob shas whose canonical content equals the effective version's.
    pub effective_shas: BTreeSet<String>,
    /// Every blob sha the file was observed under, any version.
    pub seen_shas: BTreeSet<String>,
}

/// The receipt union of the observed revs (T-000261/D8): identical bytes
/// dedup by blob sha; a same-name receipt whose bytes disagree across revs
/// is a CONFLICT — excluded from resolution and surfaced, never picked by
/// ref order.
#[derive(Debug, Default)]
pub(crate) struct DecisionUnion {
    /// Unambiguous receipts: file name → (blob sha, wire file).
    pub entries: DecisionMap,
    /// Names whose blob shas disagree across revs — fail closed.
    pub conflicts: BTreeMap<String, BTreeSet<String>>,
}

/// Fold per-rev proposal catalogs into the union view. `effective_version`
/// makes the fold order-independent: the greater seq wins; equal seq
/// prefers `withdrawn`; still-equal differing contents order by canonical
/// hash; canonically equal entries join the winner's alias set.
pub(crate) fn union_proposals<'a>(
    maps: impl IntoIterator<Item = &'a ProposalMap>,
) -> BTreeMap<String, UnionProposal> {
    let mut out: BTreeMap<String, UnionProposal> = BTreeMap::new();
    for map in maps {
        for (name, (sha, p)) in map {
            match out.get_mut(name) {
                None => {
                    out.insert(
                        name.clone(),
                        UnionProposal {
                            proposal: p.clone(),
                            effective_shas: BTreeSet::from([sha.clone()]),
                            seen_shas: BTreeSet::from([sha.clone()]),
                        },
                    );
                }
                Some(u) => {
                    u.seen_shas.insert(sha.clone());
                    match rp::effective_version(&u.proposal, p) {
                        rp::Effective::Local => {}
                        rp::Effective::Remote => {
                            u.proposal = p.clone();
                            u.effective_shas = BTreeSet::from([sha.clone()]);
                        }
                        rp::Effective::Same => {
                            u.effective_shas.insert(sha.clone());
                        }
                    }
                }
            }
        }
    }
    out
}

/// Fold per-rev receipt catalogs into the union view. The blob sha IS the
/// bytes check: same name + same sha dedups, same name + different sha is
/// a byte conflict — moved out of `entries`, into `conflicts`.
pub(crate) fn union_decisions<'a>(
    maps: impl IntoIterator<Item = &'a DecisionMap>,
) -> DecisionUnion {
    let mut out = DecisionUnion::default();
    for map in maps {
        for (name, (sha, d)) in map {
            if out.conflicts.contains_key(name) {
                out.conflicts
                    .get_mut(name)
                    .expect("checked")
                    .insert(sha.clone());
                continue;
            }
            match out.entries.get(name) {
                None => {
                    out.entries.insert(name.clone(), (sha.clone(), d.clone()));
                }
                Some((seen, _)) if seen == sha => {}
                Some((seen, _)) => {
                    let shas = BTreeSet::from([seen.clone(), sha.clone()]);
                    out.entries.remove(name);
                    out.conflicts.insert(name.clone(), shas);
                }
            }
        }
    }
    out
}

/// The proposal-channel catalogs of one read: both dev refs' views (local
/// markers, origin confirmations) and their folded union (D6/D8) — the
/// input every reader and writer of the channel shares (D9).
#[derive(Debug, Default)]
pub(crate) struct ProposalCatalogs {
    pub tips: (Option<String>, Option<String>),
    /// `(proposals, decisions)` at `refs/heads/<dev>` — empty when absent.
    pub local: (ProposalMap, DecisionMap),
    /// Same at `refs/remotes/origin/<dev>` — read only when asked (a sync
    /// pass gates it on `fetched`; sweeps read the last-seen ref as-is).
    pub origin: (ProposalMap, DecisionMap),
    /// Folded proposals by file name.
    pub proposals: BTreeMap<String, UnionProposal>,
    /// Deduped/conflicted receipts by file name.
    pub decisions: DecisionUnion,
    /// At least one rev resolved — the catalogs' readers' early return.
    pub any: bool,
}

/// Read both dev refs' catalogs and fold them (D6/D8). `read_origin`
/// decides whether the last-seen `origin/<dev>` ref joins the read.
pub(crate) fn proposal_catalogs(
    git: &GitBinary,
    root: &Path,
    dev_branch: &str,
    known: &dyn Fn(&str) -> bool,
    issues: &mut Vec<String>,
    read_origin: bool,
) -> ProposalCatalogs {
    let mut out = ProposalCatalogs::default();
    let local_rev = local_ref(dev_branch);
    let local_tip = git_sync::rev_parse(git, root, &local_rev).unwrap_or_else(|e| {
        issues.push(format!("{}: {}", local_rev, e));
        None
    });
    if let Some(tip) = local_tip.as_deref() {
        out.local = read_proposal_catalogs(git, root, tip, known, issues);
        out.any = true;
    }
    out.tips.0 = local_tip.clone();
    if read_origin {
        let origin_rev = remote_ref(dev_branch);
        match git_sync::rev_parse(git, root, &origin_rev) {
            Ok(Some(tip)) if Some(&tip) == local_tip.as_ref() => {
                out.origin = out.local.clone();
                out.tips.1 = Some(tip);
            }
            Ok(Some(tip)) => {
                // Origin issues are decision-relevant too: the union reads origin
                // proposals, so a skipped artifact there can hide a competitor.
                // Dedup exact messages — after a fast-forward both refs often
                // carry the same malformed bytes.
                let mut origin_issues = Vec::new();
                out.origin = read_proposal_catalogs(git, root, &tip, known, &mut origin_issues);
                out.tips.1 = Some(tip);
                for issue in origin_issues {
                    if !issues.contains(&issue) {
                        issues.push(issue);
                    }
                }
                out.any = true;
            }
            Ok(None) => {}
            Err(e) => issues.push(format!("{}: {}", origin_rev, e)),
        }
    }
    out.proposals = union_proposals([&out.local.0, &out.origin.0]);
    out.decisions = union_decisions([&out.local.1, &out.origin.1]);
    for (name, shas) in &out.decisions.conflicts {
        issues.push(format!(
            "{}/{}: conflicting receipt bytes across dev refs ({}) — excluded from resolution",
            rp::RULE_DECISIONS_REL_DIR,
            name,
            shas.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    out
}

/// The proposal/decision catalogs of the shared dev refs, read ONCE per
/// pass — every branch derives its own held-skill set from the same data,
/// because the catalogs behind it do not differ between branches (T-000257).
/// Reading them per branch would repeat the same tree listings and blob
/// reads N times for no new information.
struct ProposalSnapshot {
    /// (files listed in the proposals dir, parsed proposals) per dev rev —
    /// kept per-rev so a file that is malformed on one snapshot and absent
    /// or fine on the other is still held by name, exactly like reading each
    /// rev on its own.
    revs: Vec<(
        BTreeMap<String, String>,
        BTreeMap<String, (String, RuleProposalFile)>,
    )>,
    /// Folded proposals by file name (T-000261/D6) — the effective version
    /// a hold is evaluated on (D7b).
    proposals: BTreeMap<String, UnionProposal>,
    /// Receipts from BOTH revs deduped/conflicted (T-000261/D8) — a receipt
    /// on either tip resolves; a byte conflict never does.
    decisions: DecisionUnion,
}

/// `docs/sdh_skills/<rule>.md` paths the shared planner must not touch on the
/// branch owned by `owner_login` — every rule that login has an UNRESOLVED
/// proposal for in the dev catalogs this install can see (T-000257).
///
/// Both dev snapshots are read — the local ref AND `origin`'s — because a
/// local dev that lags or has diverged must not hide a fresh proposal and
/// let the planner clobber the proposed text on the proposer's branch. A
/// proposal is unresolved while its blob sha has no decision receipt with a
/// matching `decided_rev` in EITHER catalog; an artifact the catalog reader
/// could not parse is held by name — never silently trusted.
///
/// `None` = the proposals dir itself could not be listed: the caller holds
/// EVERY skill path on that branch rather than guess.
fn load_proposal_snapshot(
    db: &AppDb,
    git: &GitBinary,
    root: &Path,
    dev_branch: &str,
) -> Option<ProposalSnapshot> {
    let known: HashSet<String> = crate::sync::skills::list_skill_templates(db)
        .map(|v| v.into_iter().map(|(name, _)| name).collect())
        .unwrap_or_default();
    let known_fn = |r: &str| known.contains(r);
    // A ref that exists but cannot be resolved is not an absent catalog — it
    // is a catalog we cannot evaluate, and the conservative answer is the
    // same one an unreadable proposals dir gets: hold every skill path.
    let mut revs: Vec<String> = Vec::new();
    for r in [local_ref(dev_branch), remote_ref(dev_branch)] {
        match git_sync::rev_parse(git, root, &r) {
            Ok(Some(rev)) => revs.push(rev),
            Ok(None) => {}
            Err(_) => return None,
        }
    }
    // Identical tips carry identical catalogs — read them once.
    revs.sort();
    revs.dedup();
    let proposals_dir = [rp::RULE_PROPOSALS_REL_DIR.to_string()];
    let mut snap = ProposalSnapshot {
        revs: Vec::new(),
        proposals: BTreeMap::new(),
        decisions: DecisionUnion::default(),
    };
    let mut decision_maps = Vec::new();
    for rev in &revs {
        let names = match ls_tree(git, root, rev, &proposals_dir) {
            Ok(m) => m,
            Err(_) => return None,
        };
        // The reader's own diagnostics reach the user through the proposal
        // channel's pass; here malformed files only matter as "hold by name".
        let mut issues = Vec::new();
        let (proposals, decisions) = read_proposal_catalogs(git, root, rev, &known_fn, &mut issues);
        decision_maps.push(decisions);
        snap.revs.push((names, proposals));
    }
    snap.proposals = union_proposals(snap.revs.iter().map(|(_, p)| p));
    snap.decisions = union_decisions(decision_maps.iter());
    Some(snap)
}

/// The held-skill set of one branch owner, derived from a snapshot already
/// read for the pass — pure computation, no git calls.
///
/// T-000261/D7b: the hold follows the EFFECTIVE version of each proposal
/// file — an older revision the union fold dropped never holds on its own
/// (a local seq-1 without a receipt does not hold once the effective seq-2
/// resolved on origin; a withdrawn effective version's stale open revision
/// stops holding too). Conservative cases keep holding: a file listed but
/// unparseable on any rev, a malformed receipt, and the D8 same-name
/// receipt conflict — none of them resolves anything.
fn held_skills_for(snapshot: &ProposalSnapshot, owner_login: &str) -> BTreeSet<String> {
    // `decided_rev`s of every parsed receipt of this login — conflicted
    // names are absent from `entries` by construction, so a byte-conflicted
    // receipt never releases a hold.
    let mut resolved: BTreeSet<String> = BTreeSet::new();
    for (_, (_, d)) in &snapshot.decisions.entries {
        if ss::logins_equal(&d.login, owner_login) {
            resolved.insert(d.decided_rev.clone());
        }
    }
    let mut held: BTreeSet<String> = BTreeSet::new();
    for (names, proposals) in &snapshot.revs {
        for path in names.keys() {
            let Some(name) = path.rsplit('/').next() else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            let Some((rule, login)) = stem.rsplit_once('.') else {
                continue;
            };
            if !ss::logins_equal(login, owner_login) {
                continue;
            }
            if !proposals.contains_key(name) {
                // Listed but unparseable / unreadable / capped / symlinked:
                // it might be an unresolved proposal — hold the skill.
                held.insert(format!("{}/{}.md", SKILLS_DIR, rule));
            }
        }
    }
    for u in snapshot.proposals.values() {
        if !ss::logins_equal(&u.proposal.login, owner_login) {
            continue;
        }
        if u.proposal.status == crate::models::proposal_status::OPEN
            && u.effective_shas.iter().all(|s| !resolved.contains(s))
        {
            held.insert(format!("{}/{}.md", SKILLS_DIR, u.proposal.rule));
        }
    }
    held
}

/// The held-skill set for one target branch of `pass` (`None` = hold them
/// all). `None` structure is answered the same way — without a structure the
/// catalogs cannot be located, and a guessed answer is worse than a held one.
fn pending_skill_holds_for(
    catalogs: &Option<ProposalSnapshot>,
    pass: &RepoPass,
    branch: &str,
) -> Option<BTreeSet<String>> {
    catalogs
        .as_ref()
        .map(|s| held_skills_for(s, &branch_owner_login(pass, branch)))
}

/// T-000241: a permanent refusal of the shared dev branch keeps this repo's
/// committed receipts from reaching origin — mark their `pub_state`
/// `blocked` so the UI shows it. They stay in the retry queue (`pending` +
/// `blocked` are both publishable); an origin-confirmed receipt still
/// settles `published`. A non-fast-forward is a fixable divergence, not a
/// refusal, and never lands here.
fn mark_receipts_blocked(db: &AppDb, pass: &RepoPass, branch: &str) {
    let dev = pass.structure.as_ref().map(|s| s.main.dev_branch.as_str());
    if dev.is_some_and(|d| same_branch(d, branch)) {
        let _ = db.block_pending_rule_acceptances(pass.repo.id);
    }
}

// ---------------------------------------------------------------------------
// Commands' logic
// ---------------------------------------------------------------------------

/// Paths probed for a user-section `.gitignore` line that still ignores them.
/// Folders are probed through a file inside, since a folder pattern
/// (`dir/`) only matches something git knows to be a folder.
/// T-000243: with the specs policy off, `docs/superpowers/` is not a shared
/// path — a user rule ignoring it is the user's own business and is neither
/// probed nor offered for removal.
fn probe_paths(share_specs: bool) -> Vec<String> {
    let mut v: Vec<String> = SHARED_UNIGNORED_LINES
        .iter()
        .filter(|l| share_specs || (**l != SPECS_IGNORE_LINE && **l != CODEX_IGNORE_LINE))
        .map(|l| {
            if l.ends_with('/') {
                format!("{}sdh-probe.md", l)
            } else {
                l.to_string()
            }
        })
        .collect();
    v.push(STRUCTURE_REL_PATH.to_string());
    v.push(format!("{}/sdh-probe.json", REQUESTS_REL_DIR));
    v
}

fn managed_block_lines(text: &str) -> HashSet<u32> {
    let mut inside = false;
    let mut set = HashSet::new();
    for (i, l) in text.lines().enumerate() {
        let n = (i + 1) as u32;
        if l.contains("solo-dev-hub:begin") {
            inside = true;
        }
        if inside {
            set.insert(n);
        }
        if l.contains("solo-dev-hub:end") {
            inside = false;
        }
    }
    set
}

/// User-section lines of the repo's own `.gitignore` that still ignore one of
/// `probes` (a file path, probed with `git check-ignore -v`). Lines of the
/// managed block are not reported (the sync rewrites it).
fn ignoring_lines(
    git: &GitBinary,
    root: &Path,
    probes: &[String],
) -> Result<Vec<IgnoreLine>, String> {
    let mut input = Vec::new();
    for p in probes {
        input.extend_from_slice(p.as_bytes());
        input.push(0);
    }
    let out = run_with_stdin(
        git,
        root,
        &["check-ignore", "-v", "-z", "--no-index", "--stdin"],
        input,
    )?;
    match out.status.code() {
        Some(0) | Some(1) => {}
        _ => {
            return Err(format!(
                "git check-ignore failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
    let text = std::fs::read_to_string(root.join(".gitignore")).unwrap_or_default();
    let managed = managed_block_lines(&text);
    let lines: Vec<&str> = text.lines().collect();
    let fields = split_nul(&out.stdout);
    let mut found: BTreeMap<u32, String> = BTreeMap::new();
    for rec in fields.chunks(4) {
        if rec.len() < 4 {
            break;
        }
        let (source, line_no, pattern) = (&rec[0], &rec[1], &rec[2]);
        if source != ".gitignore" || pattern.starts_with('!') {
            continue;
        }
        let Ok(n) = line_no.parse::<u32>() else {
            continue;
        };
        if managed.contains(&n) {
            continue;
        }
        let text = lines
            .get((n - 1) as usize)
            .map(|l| l.to_string())
            .unwrap_or_else(|| pattern.clone());
        found.insert(n, text);
    }
    Ok(found
        .into_iter()
        .map(|(line_no, text)| IgnoreLine { line_no, text })
        .collect())
}

/// User-section lines of the repo's own `.gitignore` that still ignore a shared
/// path. T-000243: `share_specs` filters the specs folder out of the probe set
/// when the policy is off (see `probe_paths`).
pub fn blocking_ignore_lines(
    git: &GitBinary,
    root: &Path,
    share_specs: bool,
) -> Result<Vec<IgnoreLine>, String> {
    ignoring_lines(git, root, &probe_paths(share_specs))
}

/// T-000243 review: user-section lines that still ignore `docs/superpowers/`
/// while the effective policy shares it. The shared enumeration honours
/// `.gitignore` (`ls-files --others --exclude-standard`), so such a rule makes
/// the folder silently never travel — the recurring pass diagnoses it here,
/// while the removal itself stays behind the explicit-confirmation preflight
/// flow of the shared switch. Covers a repo that was enabled with the flag off
/// and switched on later, and one that upgraded to this feature already shared.
fn specs_blocking_lines(git: &GitBinary, root: &Path) -> Result<Vec<IgnoreLine>, String> {
    // T-000247: the flag gates both agent-material folders.
    ignoring_lines(
        git,
        root,
        &[
            format!("{}sdh-probe.md", SPECS_IGNORE_LINE),
            format!("{}sdh-probe.md", CODEX_IGNORE_LINE),
        ],
    )
}

/// The recurring diagnosis of the ON policy: user rules that keep a gated
/// folder ignored are reported once per change (`fresh_issues`), per folder,
/// never removed.
fn diagnose_specs_blocking(git: &GitBinary, pass: &mut RepoPass, role: Role, share_specs: bool) {
    if !share_specs || role == Role::Pending {
        return;
    }
    for folder in [SPECS_IGNORE_LINE, CODEX_IGNORE_LINE] {
        let blocking = match ignoring_lines(git, &pass.root, &[format!("{}sdh-probe.md", folder)]) {
            Ok(b) => b,
            Err(e) => {
                pass.issue(
                    repo_issue(Code::ManagedFileFailed, &pass.repo)
                        .target(".gitignore")
                        .detail(format!(
                            "could not check whether {} is ignored: {}",
                            folder, e
                        )),
                );
                continue;
            }
        };
        if blocking.is_empty() {
            continue;
        }
        let rules: Vec<&str> = blocking.iter().map(|l| l.text.as_str()).collect();
        pass.issue(
            repo_issue(Code::ManagedFileFailed, &pass.repo)
                .target(".gitignore")
                .detail(format!(
                    "user rule(s) [{}] still ignore {}: the specs policy is on but the \
                 folder is ignored, so it never travels. Remove the rule(s) in the preflight of \
                 the shared switch (or switch the specs off); they are never removed automatically",
                    rules.join(", "),
                    folder
                )),
        );
    }
}

fn repo_root(repo: &Repository) -> Result<PathBuf, String> {
    let p = repo
        .local_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| "the repository has no local path".to_string())?;
    let root = PathBuf::from(p);
    if !is_git_repo(&root) {
        return Err("the repository is not a git checkout".into());
    }
    Ok(root)
}

pub fn shared_mode_preflight(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
) -> Result<SharedPreflight, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    // T-000227: the owner or a verified administrator only (the frontend
    // verifies the install's own login against GitHub before it asks).
    if let (Some(gh), Some(login)) = (repo.github_name.as_deref(), db.github_login()) {
        if !ss::can_enable_shared(gh, &login, &ss::AdminVerified::load(db)) {
            return Err(ss::refusal_not_owner_or_admin(&login, gh));
        }
    }
    let root = repo_root(&repo)?;
    let branch = db
        .get_autocommit_branch(repo_id)
        .map_err(|e| e.to_string())?
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty());
    // T-000243: the owner's own stored policy — preflight also runs before a
    // role exists, and with specs opted out the folder is not a shared path,
    // so a user rule ignoring it is not a blocker to offer for removal.
    let share_specs = own_share_specs(db, repo_id);
    Ok(SharedPreflight {
        blocking_lines: blocking_ignore_lines(git, &root, share_specs)?,
        missing_project: repo.project_id.is_none(),
        missing_dev_branch: branch.is_none(),
    })
}

/// Remove exactly the given 1-based lines (and only when they still read the
/// same) from `<root>/.gitignore`.
fn remove_ignore_lines(root: &Path, lines: &[IgnoreLine]) -> Result<(), String> {
    let path = root.join(".gitignore");
    let text = std::fs::read_to_string(&path).map_err(|e| format!(".gitignore: {}", e))?;
    let drop: HashMap<u32, &str> = lines.iter().map(|l| (l.line_no, l.text.as_str())).collect();
    let mut out = String::with_capacity(text.len());
    for (i, l) in text.split_inclusive('\n').enumerate() {
        let n = (i + 1) as u32;
        if let Some(expect) = drop.get(&n) {
            if l.trim_end_matches(['\r', '\n']) == *expect {
                continue;
            }
        }
        out.push_str(l);
    }
    std::fs::write(&path, out).map_err(|e| format!(".gitignore: {}", e))
}

pub fn enable_shared_mode(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    remove_lines: bool,
) -> Result<(), String> {
    configure_shared_mode(db, git, repo_id, remove_lines, cfg!(test))
}

pub(super) fn configure_shared_mode(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    remove_lines: bool,
    fixture_write_structure: bool,
) -> Result<(), String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let login = db.github_login().ok_or_else(|| {
        "the GitHub login of this install is unknown - save the token again".to_string()
    })?;
    let gh = repo
        .github_name
        .clone()
        .ok_or_else(|| "shared mode needs a GitHub repository".to_string())?;
    // T-000243 review (second pass): the whole read→build→write sequence of
    // the POLICY-BEARING structure runs under the per-repo guard (see
    // `specs_policy_guard`). Without it an enable could interleave with a
    // specs save / a sync's policy section: the structure built from the old
    // flag would be written after the sync already published the new one, and
    // the next pass would commit the stale policy. The DB flips sit inside
    // the guard as well, so the mode and the published structure are one
    // coherent snapshot.
    let guard = specs_policy_guard(repo_id);
    let _guard = guard.lock().unwrap();
    // T-000243 review (ninth pass): re-read the binding UNDER the guard —
    // a repath that completed while this command queued must not leave the
    // structure work (or the generation bump) on the obsolete checkout.
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let root = repo_root(&repo)?;
    let existing = ss::read_structure_file(&root, &gh, &ss::AdminVerified::load(db))?;
    // Validates: owner or administrator, project, dev branch.
    let built = ss::build_structure(db, repo_id, &login, existing.as_ref())?;
    // T-000243: the blocking check follows the policy being published — with
    // specs opted out the folder stays ignored and its rules are no blocker.
    let blocking = blocking_ignore_lines(git, &root, own_share_specs(db, repo_id))?;
    if !blocking.is_empty() {
        if !remove_lines {
            return Err(format!(
                "{} .gitignore line(s) still ignore shared files",
                blocking.len()
            ));
        }
        remove_ignore_lines(&root, &blocking)?;
    }
    db.set_shared_mode(repo_id, true)
        .map_err(|e| e.to_string())?;
    db.set_shared_role(repo_id, Some("main"))
        .map_err(|e| e.to_string())?;
    // T-000243 review (sixth pass): the lifecycle moved — passes sealed
    // under the pre-enable generation settle no status.
    bump_lifecycle_generation(repo_id, &root);
    // The maintenance publisher derives a new structure from the authorized
    // owner binding. Do not manufacture dirty checkout metadata it would
    // later have to clear to fast-forward that same publication.
    if fixture_write_structure {
        ss::write_structure_if_changed(&root, &built)?;
    }
    register_merge_driver(git, &root)?;
    // A deletion of `.sdh/` that never reached the remote is obsolete now: the
    // owner wants sharing on again, so it must not be pushed later.
    let mut imp = ss::read_shared_import(db, repo_id);
    if imp.disabling.take().is_some() {
        ss::write_shared_import(db, repo_id, &imp)?;
    }
    Ok(())
}

/// T-000243: store the owner's `docs/superpowers/` choice for `repo_id`.
/// Refused unless this install knows its GitHub login and may act as the
/// repo's main — the owner, or an administrator verified by the frontend (the
/// same trust rule as switching shared mode on) — so a contributor, a pending
/// helper or an unknown login cannot flip the flag, not even through a direct
/// IPC call. The ROLE is refused before the capability: a verified
/// administrator of an organization this install participates in as a
/// contributor / pending helper is still not that repo's main here.
/// Settable before sharing is enabled; the structure publish, the
/// `.gitignore` render and the pathspecs follow on the next sync. The write
/// and its diagnosis run under the per-repo policy guard, so the answer is
/// never given while a sync's policy section could still commit the old flag.
/// Returns a warning note when the flag was switched ON for a repo that
/// already shares and user rules still keep the folder ignored.
pub fn set_repo_share_specs(db: &AppDb, repo_id: i64, on: bool) -> Result<Option<String>, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let gh = repo
        .github_name
        .clone()
        .ok_or_else(|| "the specs switch needs a repository linked to GitHub".to_string())?;
    let login = db.github_login().ok_or_else(|| {
        "the GitHub login of this install is unknown - save the token again".to_string()
    })?;
    // T-000243 review: serialize with the sync's policy section of this repo
    // (see `specs_policy_guard`) — one coherent snapshot, either order. The
    // guard is taken before the role read and the capability check, so the
    // whole check+write pair stays atomic against a sync in flight.
    let guard = specs_policy_guard(repo_id);
    let _guard = guard.lock().unwrap();
    // Re-read the binding under the guard: the checkout check below must
    // run against the CURRENT local path (T-000243 review, ninth pass).
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    // The ROLE is refused before the capability: a verified administrator of
    // an organization this install participates in as a contributor / pending
    // helper is still not that repo's main here. Read under the guard, so the
    // role cannot be settled mid-check.
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if matches!(
        state.shared_role.as_deref(),
        Some("contributor") | Some("pending")
    ) {
        return Err(format!(
            "the specs switch belongs to the repo's main: this install participates in {} as a {}",
            gh,
            state.shared_role.unwrap_or_default()
        ));
    }
    if !ss::can_enable_shared(&gh, &login, &ss::AdminVerified::load(db)) {
        return Err(ss::refusal_not_owner_or_admin(&login, &gh));
    }
    // T-000243 review: switching a repo that already shares ON while user
    // rules still ignore the folder would silently keep the specs local (the
    // shared enumeration honours .gitignore) — the next sync diagnoses it as
    // an issue, and the setter says it right away. A repo without a usable
    // checkout (preconfiguration before the first clone) has nothing to check.
    let note = if on && is_shared_state(&state) {
        crate::git_ops::cached_git()
            .and_then(|git| repo_root(&repo).ok().map(|root| (git, root)))
            .and_then(|(git, root)| specs_blocking_lines(&git, &root).ok())
            .filter(|lines| !lines.is_empty())
            .map(|lines| {
                let rules: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
                format!(
                    "shared folder(s) (docs/superpowers/, docs/codex/) are still ignored by \
                     user .gitignore rule(s) [{}]: they will not travel until the rules are \
                     removed in the preflight of the shared switch",
                    rules.join(", ")
                )
            })
    } else {
        None
    };
    db.set_repo_share_specs(repo_id, on)
        .map_err(|e| e.to_string())?;
    Ok(note)
}

/// Tracked files only (no untracked ones) under `paths`.
pub(super) fn ls_files_tracked(
    git: &GitBinary,
    root: &Path,
    paths: &[String],
) -> Result<Vec<String>, String> {
    Ok(split_nul(&git_bytes(
        git,
        root,
        &["ls-files", "-z"],
        paths,
    )?))
}

/// Managed `.sdh/` paths removed by disable, including the chronology pair.
fn sdh_tracked_paths() -> Vec<String> {
    vec![
        STRUCTURE_REL_PATH.to_string(),
        super::topology::PATH.to_string(),
        REQUESTS_REL_DIR.to_string(),
        rp::RULE_PROPOSALS_REL_DIR.to_string(),
        rp::RULE_DECISIONS_REL_DIR.to_string(),
        APP_VERSIONS_REL_DIR.to_string(),
        PROTOCOL_PATH.to_string(),
        crate::sync::edit_clocks::CLOCKS_DIR.to_string(),
    ]
}

fn remove_sdh_files(root: &Path, tracked: &[String]) {
    use crate::sync::edit_clocks::CLOCKS_DIR;
    let _ = std::fs::remove_file(root.join(STRUCTURE_REL_PATH));
    let _ = std::fs::remove_file(root.join(super::topology::PATH));
    let _ = std::fs::remove_file(root.join(PROTOCOL_PATH));
    let clocks = root.join(CLOCKS_DIR);
    let mut dirs = BTreeSet::new();
    let prefix = format!("{CLOCKS_DIR}/");
    for rel in tracked.iter().filter(|p| p.starts_with(&prefix)) {
        let file = root.join(rel);
        let parents = file
            .ancestors()
            .skip(1)
            .take_while(|p| *p != root)
            .collect::<Vec<_>>();
        if parents
            .iter()
            .all(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()))
        {
            let _ = std::fs::remove_file(&file);
            dirs.extend(
                parents
                    .into_iter()
                    .filter(|p| p.starts_with(&clocks))
                    .map(Path::to_owned),
            );
        }
    }
    for dir in dirs.iter().rev() {
        let _ = std::fs::remove_dir(dir);
    }
    for dir in [
        REQUESTS_REL_DIR,
        rp::RULE_PROPOSALS_REL_DIR,
        rp::RULE_DECISIONS_REL_DIR,
        APP_VERSIONS_REL_DIR,
    ] {
        if let Ok(entries) = std::fs::read_dir(root.join(dir)) {
            for e in entries.flatten() {
                if matches!(e.file_type(), Ok(t) if t.is_file()) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let _ = std::fs::remove_dir(root.join(dir));
    }
    let _ = std::fs::remove_dir(root.join(".sdh"));
}

/// Switch shared mode off (spec R15). Only the owner (shared mode on, role main)
/// can. The deletion of the tracked `.sdh/project.json` and `.sdh/requests/*` is
/// committed HERE on the dev branch, after a fetch: once the switch is off the
/// sync no longer treats the repo as shared. The database is flipped LAST, after
/// the commit succeeded. If the push fails the repo keeps a `push_failed` status
/// and a `disabling` marker, and the next sync retries the push until the
/// deletion reached origin. With nothing tracked (never synced) only the files
/// are removed.
pub fn disable_shared_mode(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
) -> Result<SharedDisableResult, String> {
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if !state.shared_mode || state.shared_role.as_deref().is_some_and(|r| r != "main") {
        return Err("shared mode can only be switched off by the owner of the repo".into());
    }
    // T-000243 review (second pass): the switch-off DELETES the policy-bearing
    // structure (a commit and a push of the deletion), so it is serialized
    // with everything else that reads or writes it — phase B's policy section
    // (the guard spans its commit + push too), the specs setter, enable and
    // the approval. Without the guard a phase B publishing the structure
    // could interleave with the deletion commit and resurrect `.sdh/`.
    let guard = specs_policy_guard(repo_id);
    let _guard = guard.lock().unwrap();
    // T-000243 review (ninth pass): same rebind rule as enable — the
    // checkout this deletion commits to is the CURRENT binding, read
    // under the guard, and the generation bump keys off it.
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let root = repo_root(&repo)?;
    // T-000243 review (third pass): the operation-validity check is repeated
    // UNDER the guard — a first disable (or the approval) that queued on it
    // before must not be followed by a second run acting on the stale state
    // read above.
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if !state.shared_mode || state.shared_role.as_deref().is_some_and(|r| r != "main") {
        return Err("shared mode can only be switched off by the owner of the repo".into());
    }
    let sdh = sdh_tracked_paths();
    let tracked = ls_files_tracked(git, &root, &sdh)?;
    // The participants' branches carry `.sdh/` too (the sync plumbed it there):
    // read them before the file is gone.
    let participant_branches: Vec<String> = repo
        .github_name
        .as_deref()
        .and_then(|gh| {
            ss::read_structure_file(&root, gh, &ss::AdminVerified::load(db))
                .ok()
                .flatten()
        })
        .map(|s| s.participants.iter().map(|p| p.branch.clone()).collect())
        .unwrap_or_default();
    let dev = own_branch_of(db, repo_id);
    let fetch_ok = git_sync::fetch(git, &root, REMOTE).is_ok();
    let login = db.github_login().unwrap_or_default();
    let (_, body) = commit_message(&login);
    let subject = REMOVAL_SUBJECT;
    let mut committed = false;

    if tracked.is_empty() {
        remove_sdh_files(&root, &tracked);
    } else {
        let dev = dev.clone().ok_or_else(|| {
            "no dev branch is set: cannot commit the removal of .sdh/".to_string()
        })?;
        let cur = current_branch(git, &root).ok().flatten();
        if cur.as_deref().is_some_and(|c| same_branch(c, &dev)) {
            remove_sdh_files(&root, &tracked);
            let paths: Vec<PathBuf> = tracked.iter().map(PathBuf::from).collect();
            match commit_paths(
                git,
                &root,
                &dev,
                &paths,
                subject,
                Some(&body),
                SDH_COMMIT_NAME,
                SDH_COMMIT_EMAIL,
            ) {
                Ok(o) => committed = matches!(o, CommitOutcome::Committed { .. }),
                Err(e) => {
                    // Put the files back: nothing was switched off.
                    let _ = git_bytes(git, &root, &["checkout", "HEAD"], &tracked);
                    return Err(e);
                }
            }
        } else {
            if !matches!(
                git_sync::rev_parse(git, &root, &local_ref(&dev)),
                Ok(Some(_))
            ) {
                return Err(format!("the dev branch '{}' does not exist locally", dev));
            }
            if matches!(
                git_sync::rev_parse(git, &root, &remote_ref(&dev)),
                Ok(Some(_))
            ) && git_sync::fast_forward_ref(git, &root, &dev, &remote_ref(&dev))?
                == FfOutcome::Diverged
            {
                return Err(format!(
                    "{} has diverged from origin/{}: merge it first",
                    dev, dev
                ));
            }
            let in_branch = ls_tree(git, &root, &local_ref(&dev), &sdh)?;
            let changes: Vec<FileChange> = in_branch
                .keys()
                .map(|p| FileChange {
                    rel_path: PathBuf::from(p),
                    content: None,
                })
                .collect();
            let res = git_sync::commit_files_to_branch(
                git,
                &root,
                &dev,
                &changes,
                &format!("{}\n\n{}", subject, body),
                SDH_COMMIT_NAME,
                SDH_COMMIT_EMAIL,
            )?;
            if matches!(res, BranchCommit::RefMoved) {
                return Err("the dev branch moved meanwhile: try again".into());
            }
            committed = matches!(res, BranchCommit::Committed { .. });
            remove_sdh_files(&root, &tracked);
        }
    }

    // The commit is done: now the switch.
    db.set_shared_mode(repo_id, false)
        .map_err(|e| e.to_string())?;
    db.set_shared_role(repo_id, None)
        .map_err(|e| e.to_string())?;
    db.set_shared_status(repo_id, None)
        .map_err(|e| e.to_string())?;
    // T-000241: the proposal channel's local state dies with the share —
    // the catalogs are deleted on dev by the commit above, the tables
    // (proposals, acceptances, seq) are cleaned here.
    let _ = db.delete_rule_proposal_state(repo_id);
    // T-000243 review (sixth pass): the lifecycle moved — passes sealed
    // under the pre-disable generation settle no status (this covers the
    // `disabling` marker write below as well: same transition).
    bump_lifecycle_generation(repo_id, &root);

    // The same deletion on every participant branch (BUG-3): a contributor
    // whose own branch kept `.sdh/project.json` would otherwise carry it for
    // good. Best effort per branch -- a branch that cannot be brought forward is
    // reported and left to the contributor's own clean-up.
    let mut extra: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    if !tracked.is_empty() {
        for b in clean_recipients(participant_branches) {
            if dev.as_deref().is_some_and(|d| same_branch(d, &b)) {
                continue;
            }
            match remove_sdh_from_branch(git, &root, &b, &sdh, &login) {
                Ok(true) => extra.push(b),
                Ok(false) => {}
                Err(e) => skipped.push(format!("{}: {}", b, e)),
            }
        }
    }
    let skipped_note = (!skipped.is_empty()).then(|| {
        format!(
            "`.sdh/` was not removed from participant branch(es): {}",
            skipped.join("; ")
        )
    });

    let dev = dev.filter(|_| committed);
    let mut to_push: Vec<String> = dev.iter().cloned().collect();
    to_push.extend(extra.iter().cloned());
    let Some(marker) = to_push.first().cloned() else {
        return Ok(SharedDisableResult {
            pushed: false,
            note: Some(match skipped_note {
                Some(s) => format!("nothing to commit; {}", s),
                None => "nothing to commit".into(),
            }),
        });
    };
    let refs: Vec<&str> = to_push.iter().map(String::as_str).collect();
    let failure = match git_sync::push_branches(git, &root, REMOTE, &refs) {
        Ok(results)
            if results
                .iter()
                .all(|(_, o)| matches!(o, PushOutcome::Pushed | PushOutcome::UpToDate)) =>
        {
            let mut notes: Vec<String> = Vec::new();
            if !fetch_ok {
                notes.push("fetch failed before committing".into());
            }
            notes.extend(skipped_note);
            return Ok(SharedDisableResult {
                pushed: true,
                note: (!notes.is_empty()).then(|| notes.join("; ")),
            });
        }
        Ok(results) => format!("push of {} was refused: {:?}", to_push.join(", "), results),
        Err(e) => format!("push failed: {}", e),
    };
    // Keep the repo in the shared pass until the deletion reaches origin.
    let mut imp = ss::read_shared_import(db, repo_id);
    imp.disabling = Some(marker);
    imp.disabling_branches = extra;
    ss::write_shared_import(db, repo_id, &imp)?;
    db.set_shared_status(repo_id, Some(SharedStatus::PushFailed.as_str()))
        .map_err(|e| e.to_string())?;
    Ok(SharedDisableResult {
        pushed: false,
        note: Some(format!("{} - it is retried on the next sync", failure)),
    })
}

/// Delete `.sdh/` from the local copy of `branch` (a branch that is not checked
/// out) with plumbing, first bringing it up to origin's copy. `Ok(false)` when
/// there is nothing to delete. Refused when the branch holds commits that are
/// not sync commits or has diverged from origin.
fn remove_sdh_from_branch(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    sdh: &[String],
    login: &str,
) -> Result<bool, String> {
    let remote = remote_ref(branch);
    let has_remote = matches!(git_sync::rev_parse(git, root, &remote), Ok(Some(_)));
    if has_remote && git_sync::fast_forward_ref(git, root, branch, &remote)? == FfOutcome::Diverged
    {
        return Err(format!("it has diverged from origin/{}", branch));
    }
    if !matches!(
        git_sync::rev_parse(git, root, &local_ref(branch)),
        Ok(Some(_))
    ) {
        return Ok(false);
    }
    let in_branch = ls_tree(git, root, &local_ref(branch), sdh)?;
    if in_branch.is_empty() {
        return Ok(false);
    }
    if !local_only_commits_are_ours(git, root, branch)? {
        return Err("it holds commits that are not sync commits".into());
    }
    let changes: Vec<FileChange> = in_branch
        .keys()
        .map(|p| FileChange {
            rel_path: PathBuf::from(p),
            content: None,
        })
        .collect();
    let (_, body) = commit_message(login);
    let res = git_sync::commit_files_to_branch(
        git,
        root,
        branch,
        &changes,
        &format!(
            "chore(sdh-sync): remove shared project structure\n\n{}",
            body
        ),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )?;
    match res {
        BranchCommit::Committed { .. } => Ok(true),
        BranchCommit::NothingToCommit => Ok(false),
        BranchCommit::RefMoved => Err("it moved meanwhile".into()),
    }
}

/// Include requests published on the owner ref even while the checked-out
/// dev branch is waiting for its chronology fast-forward.
fn all_join_requests(
    db: &AppDb,
    git: Option<&GitBinary>,
    root: &Path,
    repo: &Repository,
    dev: Option<&str>,
) -> Vec<JoinRequest> {
    let Some(gh) = repo.github_name.as_deref() else {
        return Vec::new();
    };
    let admins = ss::AdminVerified::load(db);
    let structure = ss::read_structure_file(root, gh, &admins).ok().flatten();
    let mut out = ss::list_requests(root, gh, &admins);
    let (Some(git), Some(dev)) = (git, dev) else {
        return out;
    };
    let Ok(Some(remote)) = git_sync::rev_parse(git, root, &remote_ref(dev)) else {
        return out;
    };
    let Ok(tree) = ls_tree(git, root, &remote, &[REQUESTS_REL_DIR.to_string()]) else {
        return out;
    };
    for path in tree.keys().take(ss::MAX_REQUEST_FILES) {
        let Some(stem) = path
            .rsplit('/')
            .next()
            .and_then(|n| n.strip_suffix(".json"))
        else {
            continue;
        };
        let Ok(Some(bytes)) =
            git_sync::show_file_capped(git, root, &remote, path, ss::MAX_REQUEST_FILE_BYTES)
        else {
            continue;
        };
        let Some(req) = ss::request_from_bytes(stem, &bytes, structure.as_ref()) else {
            continue;
        };
        if !out.iter().any(|r| ss::logins_equal(&r.login, &req.login)) {
            out.push(req);
        }
    }
    // A checkout can also lag behind the owner's approval. Its stale
    // request must disappear once the fetched structure enrolls the login.
    if let Ok(published) = trusted_owner_structure(db, git, repo, root, &remote) {
        out.retain(|r| ss::derive_role(Some(&published), Some(&r.login)) == Some(Role::Pending));
    }
    out.sort_by_key(|r| r.login.to_ascii_lowercase());
    out
}

/// Main: approve the join request of `login` (from the work tree or, when the
/// owner is on another branch, from `origin/<dev>`). The structure file gains
/// the participant (with a number band) and a work-tree request file is
/// deleted; the approval then commits and pushes itself to the dev branch —
/// the request rode there the moment it was filed, the answer must not wait
/// for a sync that may never run (T-000254). A refusal (diverged dev, a moved
/// ref, a failed push, no git) leaves the local write standing: the next sync
/// publishes it, and `published`/`note` in the result say so.
pub fn approve_join_request(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo_id: i64,
    login: &str,
) -> Result<ApproveJoinResult, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if !state.shared_mode {
        return Err("only the owner of a shared repo can approve join requests".into());
    }
    let gh = repo
        .github_name
        .clone()
        .ok_or("the repository has no GitHub name")?;
    let me = db
        .github_login()
        .ok_or_else(|| "the GitHub login of this install is unknown".to_string())?;
    // T-000243 review (second pass): the approval rebuilds and writes the
    // POLICY-BEARING structure, so it takes the same per-repo guard as phase B
    // and the specs setter. Unguarded, an approval built with the old flag
    // could land after a sync's policy section (or after a specs save) and
    // publish / commit a stale policy — or clobber the sync's structure write
    // mid-section. All the request reading, the build and the write sit
    // inside the guard.
    let guard = specs_policy_guard(repo_id);
    let _guard = guard.lock().unwrap();
    // T-000243 review (ninth pass): re-read the binding under the guard —
    // the structure write below must land on the CURRENT checkout.
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let root = repo_root(&repo)?;
    // T-000243 review (third pass): the sharing check is repeated UNDER the
    // guard — a disable queued on it between the read above and here must not
    // be followed by an approval that writes the structure back over the
    // deletion it committed. Everything below reads the state the guard
    // protects.
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if !state.shared_mode {
        return Err("only the owner of a shared repo can approve join requests".into());
    }
    if !cfg!(test) {
        return maintenance::queue_approval(db, git, &repo, &root, &me, login);
    }
    let existing = ss::read_structure_file(&root, &gh, &ss::AdminVerified::load(db))?;
    let base = ss::build_structure(db, repo_id, &me, existing.as_ref())?;
    let req = all_join_requests(db, git, &root, &repo, Some(&base.main.dev_branch))
        .into_iter()
        .find(|r| ss::logins_equal(&r.login, login))
        .ok_or_else(|| format!("no join request from {}", login))?;
    let next = ss::approve_request(&base, &req)?;
    ss::write_structure_if_changed(&root, &next)?;
    if let Ok(entries) = std::fs::read_dir(root.join(REQUESTS_REL_DIR)) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name
                .strip_suffix(".json")
                .is_some_and(|s| ss::logins_equal(s, &req.login))
            {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let (published, note) = publish_approval(
        db,
        git,
        &repo,
        &root,
        &base.main.dev_branch,
        &next,
        &req.login,
        &me,
    );
    if !published {
        let _ = db.set_shared_status(repo_id, Some(SharedStatus::PushFailed.as_str()));
    }
    Ok(ApproveJoinResult {
        structure: next,
        published,
        note,
    })
}

/// T-000254: commit the approval onto the shared dev branch and push it, the
/// way `disable_shared_mode` commits the `.sdh/` deletion. The dev branch is
/// brought up to `origin/<dev>` first (a real divergence defers publishing to
/// the next sync's own merge pass). When dev is checked out here the commit
/// is a pathspec work-tree commit of the files the approval just touched;
/// when it is not, the same change lands by plumbing — the structure's
/// canonical bytes plus a deletion per request file the approved login has
/// tracked on dev. Returns `(published, note)` — every refusal keeps the
/// work-tree state, so the next sync finishes the job exactly as before.
fn publish_approval(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo: &Repository,
    root: &Path,
    dev: &str,
    next: &ProjectStructure,
    approved_login: &str,
    me: &str,
) -> (bool, Option<String>) {
    let Some(git) = git else {
        return (
            false,
            Some("no git binary: the next sync publishes the approval".into()),
        );
    };
    let remote = remote_ref(dev);
    // A failed fetch only means we compare against the last seen remote tip;
    // the push below is the real verdict.
    let _ = git_sync::fetch(git, root, REMOTE);
    let remote_tip = git_sync::rev_parse(git, root, &remote).ok().flatten();
    let dev_checked_out = current_branch(git, root)
        .ok()
        .flatten()
        .is_some_and(|c| same_branch(&c, dev));
    if remote_tip.is_some() {
        let ff = if dev_checked_out {
            git_sync::merge_ff_only(git, root, &remote)
        } else {
            git_sync::fast_forward_ref(git, root, dev, &remote)
        };
        match ff {
            Ok(FfOutcome::UpToDate) | Ok(FfOutcome::FastForwarded) | Ok(FfOutcome::LocalAhead) => {}
            Ok(FfOutcome::Diverged) => {
                return (
                    false,
                    Some(format!(
                        "{} has diverged from {}: the next sync merges it and publishes",
                        dev, remote
                    )),
                );
            }
            Err(e) => return (false, Some(e)),
        }
    }
    let (subject, body) = commit_message(me);
    // The request files dev tracks for the approved login — exact paths,
    // never the `.sdh/requests` dir: a request file that only existed
    // untracked (the fixture path of `make_participant`) leaves the dir
    // empty after its deletion and `git add` fails the pathspec
    // ("did not match"), while a dir pathspec would also sweep a DIFFERENT
    // login's untracked request into this commit.
    let mut request_paths: Vec<String> = Vec::new();
    if let Ok(tree) = ls_tree(git, root, &local_ref(dev), &[REQUESTS_REL_DIR.to_string()]) {
        for path in tree.keys() {
            let stem = path
                .strip_prefix(&format!("{}/", REQUESTS_REL_DIR))
                .and_then(|n| n.strip_suffix(".json"));
            if stem.is_some_and(|s| ss::logins_equal(s, approved_login)) {
                request_paths.push(path.clone());
            }
        }
    }
    if dev_checked_out {
        // A fast-forward may have just installed a request that was only on
        // the owner ref when approval removed the work-tree copy. Keep its
        // deletion in this commit, while preserving any local edit.
        for path in &request_paths {
            let file = root.join(path);
            if !file.exists() {
                continue;
            }
            if let Err(e) = git_sync::run_ok(git, root, &["diff", "--quiet", "HEAD", "--", path]) {
                return (false, Some(e));
            }
            if let Err(e) = std::fs::remove_file(file) {
                return (false, Some(e.to_string()));
            }
        }
        let mut paths = vec![PathBuf::from(STRUCTURE_REL_PATH)];
        paths.extend(request_paths.iter().map(PathBuf::from));
        match commit_paths(
            git,
            root,
            dev,
            &paths,
            &subject,
            Some(&body),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        ) {
            Ok(CommitOutcome::Committed { .. }) | Ok(CommitOutcome::NothingToCommit) => {}
            other => return (false, Some(format!("commit to {}: {:?}", dev, other))),
        }
    } else {
        if !matches!(git_sync::rev_parse(git, root, &local_ref(dev)), Ok(Some(_))) {
            return (
                false,
                Some(format!(
                    "no local {} branch: the next sync publishes the approval",
                    dev
                )),
            );
        }
        let mut changes = vec![FileChange {
            rel_path: PathBuf::from(STRUCTURE_REL_PATH),
            content: Some(FileContent::Bytes(
                ss::serialize_structure(next).into_bytes(),
            )),
        }];
        changes.extend(request_paths.iter().map(|p| FileChange {
            rel_path: PathBuf::from(p),
            content: None,
        }));
        match git_sync::commit_files_to_branch(
            git,
            root,
            dev,
            &changes,
            &format!("{}\n\n{}", subject, body),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        ) {
            Ok(BranchCommit::Committed { .. }) | Ok(BranchCommit::NothingToCommit) => {}
            Ok(BranchCommit::RefMoved) => {
                return (
                    false,
                    Some(format!(
                        "{} moved meanwhile; the next sync publishes the approval",
                        dev
                    )),
                );
            }
            Err(e) => return (false, Some(e)),
        }
    }
    let candidate = match git_sync::rev_parse(git, root, &local_ref(dev)) {
        Ok(Some(tip)) => tip,
        Ok(None) => return (false, Some("no owner branch for approval".into())),
        Err(error) => return (false, Some(error)),
    };
    let mut pass = new_pass(repo, root, me);
    pass.role = Some(Role::Main);
    pass.structure = Some(next.clone());
    let account = super::topology::remote_req::rule_proposal_account(db);
    let tip = match project_new_rule_receipts(db, git, &pass, remote_tip.as_deref(), &candidate) {
        Ok(Some(tip)) => tip,
        Ok(None) => return (false, Some("no approval change to publish".into())),
        Err(error) => return (false, Some(error)),
    };
    match push_owner_tips(
        db,
        git,
        root,
        &[(&tip, dev, remote_tip.as_deref())],
        &account,
    ) {
        Ok(results)
            if results
                .iter()
                .all(|(_, o)| matches!(o, PushOutcome::Pushed | PushOutcome::UpToDate)) =>
        {
            (true, None)
        }
        Ok(results) => (
            false,
            Some(format!("push of {} was refused: {:?}", dev, results)),
        ),
        Err(e) => (false, Some(format!("push failed: {}", e))),
    }
}

/// Contributor: trust the owner's current dev branch again (after the pin
/// refused a changed one).
///
/// Only offered for what the status says: a `shared_untrusted` status whose
/// detail is a changed dev branch, on an install that is not the owner.
pub fn accept_new_main_branch(db: &AppDb, repo_id: i64) -> Result<(), String> {
    let st = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if st.shared_mode || st.shared_role.as_deref() == Some("main") {
        return Err("only a contributor can accept a new dev branch of the owner".into());
    }
    let changed = st.shared_status.as_deref() == Some(SharedStatus::Untrusted.as_str())
        && st
            .shared_status_detail
            .as_deref()
            .is_some_and(|d| d.starts_with(ss::DEV_BRANCH_CHANGED_PREFIX));
    if !changed {
        return Err("the owner's dev branch has not changed: nothing to accept".into());
    }
    // T-000243 review (sixth pass): accepting a new main branch clears the
    // pin AND the status — a lifecycle-resolution action. It ran unguarded,
    // so an older pass could settle afterwards and restore the rejection
    // the user just accepted. Serialize the mutation with `finish`'s
    // freshness check and bump the generation. The generation key uses the
    // recorded local path (not `repo_root`): this command is DB-only and
    // must not start failing on a repo without a git checkout. The path is
    // read UNDER the guard so a concurrent repath cannot split the key
    // from the bump (T-000243 review, eighth pass).
    let guard = specs_policy_guard(repo_id);
    let _guard = guard.lock().unwrap();
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let key_root = PathBuf::from(repo.local_path.clone().unwrap_or_default());
    // T-000243 review (seventh pass): the eligibility check above ran
    // BEFORE the guard — a sync may have settled a different status in
    // between. Re-verify under the guard, or this accept would clear a
    // status that is no longer the refused dev-branch one.
    let st = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    let still_changed = st.shared_status.as_deref() == Some(SharedStatus::Untrusted.as_str())
        && st
            .shared_status_detail
            .as_deref()
            .is_some_and(|d| d.starts_with(ss::DEV_BRANCH_CHANGED_PREFIX));
    if !still_changed {
        return Err("the owner's dev branch has not changed: nothing to accept".into());
    }
    let mut v = ss::read_shared_import(db, repo_id);
    v.pinned_dev_branch = None;
    ss::write_shared_import(db, repo_id, &v)?;
    db.set_shared_status(repo_id, None)
        .map_err(|e| e.to_string())?;
    bump_lifecycle_generation(repo_id, &key_root);
    Ok(())
}

/// The "merge" button: merge `origin/<current branch>` into the current branch
/// (the registered driver merges the shared files by id). A conflict in code is
/// aborted and reported. The `needs_manual_merge` status is cleared only after
/// a real merge; the next sync recomputes it either way.
// ---------------------------------------------------------------------------
// T-000266: chronology activation (spec D1a)
// ---------------------------------------------------------------------------

/// The first version carrying the UTC-chronology machinery — the activation
/// gate's minimum for every participant of the shared repo.
const CHRONOLOGY_MIN_VERSION: &str = "1.25.0";
const CLOCK_PATH_MIN_VERSION: &str = "1.25.1";
const HISTORY_REPAIR_MIN_VERSION: &str = "1.25.2";
const COMPACT_MIN_VERSION: &str = "1.25.3";

fn clock_migration_allowed(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    structure: &ProjectStructure,
) -> bool {
    let published =
        git_sync::show_file_capped(git, root, tip, STRUCTURE_REL_PATH, ss::MAX_STRUCTURE_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| ss::parse_structure(&bytes).ok());
    if !published
        .is_some_and(|s| s.main == structure.main && s.participants == structure.participants)
    {
        return false;
    }
    version_blockers(git, root, tip, structure, CLOCK_PATH_MIN_VERSION).is_empty()
}

/// SemVer-ish `v >= min` on numeric triples; a malformed side never passes.
fn version_gte(v: &str, min: &str) -> bool {
    let triple = |s: &str| -> Option<(u64, u64, u64)> {
        let mut it = s.split('.');
        let a = it.next()?.parse().ok()?;
        let b = it.next()?.parse().ok()?;
        let c = it.next()?.parse().ok()?;
        it.next().is_none().then_some((a, b, c))
    };
    match (triple(v), triple(min)) {
        (Some(x), Some(m)) => x >= m,
        _ => false,
    }
}

pub(super) fn center_writers_ready(
    git: &GitBinary,
    root: &Path,
    committed: &ProjectStructure,
) -> bool {
    const MINIMUM: &str = "1.26.0";
    version_gte(env!("CARGO_PKG_VERSION"), MINIMUM)
        && committed.participants.iter().all(|p| {
            let Ok(Some(writer_tip)) = git_sync::rev_parse(git, root, &remote_ref(&p.branch))
            else {
                return false;
            };
            history_version(git, root, &writer_tip, &p.login)
                .ok()
                .flatten()
                .is_some_and(|v| version_gte(&v, MINIMUM))
        })
}

fn version_blockers(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    structure: &ProjectStructure,
    minimum: &str,
) -> Vec<String> {
    let versions = app_versions_at(git, root, tip);
    let mut blockers = Vec::new();
    let mut logins: Vec<&str> = vec![structure.main.login.as_str()];
    logins.extend(structure.participants.iter().map(|p| p.login.as_str()));
    for login in logins {
        match versions.get(&login.to_ascii_lowercase()) {
            Some(v) if version_gte(v, minimum) => {}
            Some(v) => blockers.push(format!("{} is on v{} (need >= v{})", login, v, minimum)),
            None => blockers.push(format!("{} has not published a version yet", login)),
        }
    }
    blockers
}

// Historical v1 tests explicitly construct the former release's activation
// inputs; this is not the product's status or its activation gate.
#[cfg(test)]
fn fixture_gate(db: &AppDb, git: &GitBinary, repo_id: i64) -> Result<FixtureGate, String> {
    let structure = get_repo_structure(db, Some(git), repo_id)?.ok_or("no trusted structure")?;
    let root = repo_root(&db.get_repository(repo_id).map_err(|e| e.to_string())?)?;
    let dev = &structure.main.dev_branch;
    let remote = git_sync::rev_parse(git, &root, &remote_ref(dev))?;
    let local = git_sync::rev_parse(git, &root, &local_ref(dev))?;
    let tip = remote.as_ref().or(local.as_ref()).ok_or("no dev tip")?;
    let active = protocol_active_in(
        git,
        &root,
        &local
            .iter()
            .chain(remote.iter())
            .map(String::as_str)
            .collect::<Vec<_>>(),
    )?;
    let blockers = version_blockers(git, &root, tip, &structure, CHRONOLOGY_MIN_VERSION);
    Ok(FixtureGate {
        active,
        ready: !active && blockers.is_empty(),
        blockers,
    })
}

#[cfg(test)]
struct FixtureGate {
    active: bool,
    ready: bool,
    blockers: Vec<String>,
}

#[derive(Debug)]
pub struct ActivationOutcome {
    pub commit: Option<String>,
    #[cfg_attr(not(test), allow(dead_code))] // result field used by historical fixtures only
    pub pushed: bool,
    pub note: Option<String>,
}

/// Keep the destination bytes separate from the union: an honest stamp on a
/// helper alone still requires a write to dev, even if stamping does nothing.
fn baseline_union(
    git: &GitBinary,
    root: &Path,
    dev_tip: &str,
    tips: &[String],
    rel: &str,
    migrate: bool,
) -> Result<
    (
        String,
        Option<Vec<u8>>,
        crate::sync::edit_clocks::ClockLedger,
    ),
    String,
> {
    use crate::sync::edit_clocks::{
        encoded_ledger_path, ledger_path, read_pair, ClockLedger, MAX_BYTES,
    };
    let encoded = encoded_ledger_path(rel);
    let path = encoded
        .clone()
        .filter(|_| migrate)
        .unwrap_or_else(|| ledger_path(rel));
    let mut union = ClockLedger::new(rel);
    let mut before = None;
    for tip in tips {
        let read = |location: &str| {
            git_sync::show_file_capped(git, root, tip, location, MAX_BYTES as u64)
                .map_err(|e| format!("{tip}:{location}: {e}"))
        };
        if let Some(ledger) = read_pair(rel, encoded.as_deref().filter(|_| migrate), |location| {
            read(location)?
                .map(|b| ClockLedger::parse_at(&b, location))
                .transpose()
        })? {
            union = union.merge(&ledger);
        }
        if tip == dev_tip {
            before = read(&path)?;
        }
    }
    Ok((path, before, union))
}

/// The activation commit (spec D1a steps 3-4): `.sdh/protocol.json` plus the
/// baseline-stamped ledgers of every task file, one commit on the dev branch.
/// The baseline unions the ledgers of every participant branch first, so
/// honest pre-activation stamps anywhere in the fleet survive; only keys
/// with no valid stamp receive the uniform baseline time. This is the last
/// commit whose transport resolves positionally.
#[cfg(test)]
pub(super) fn fixture_activate_chronology(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
) -> Result<ActivationOutcome, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let root = repo_root(&repo)?;
    let generation = lifecycle_generation(repo_id, &root);
    let login = db.github_login().ok_or("the GitHub login is unknown")?;
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if !state.shared_mode || state.shared_role.as_deref() != Some("main") {
        return Err("only the owner of a shared repo activates the chronology".into());
    }
    let local = get_repo_structure(db, Some(git), repo_id)?.ok_or("no trusted structure")?;
    if !ss::logins_equal(&login, &local.main.login) {
        return Err("the current login is not the shared owner".into());
    }
    {
        let guard = specs_policy_guard(repo_id);
        let _hold = guard.lock().unwrap();
        if !lifecycle_is_current(repo_id, &root, generation) {
            return Err("shared repository changed before fetch; retry".into());
        }
        git_sync::fetch_shared_heads(git, &root).map_err(|e| e.to_string())?;
    }
    let dev = &local.main.dev_branch;
    let remote = git_sync::rev_parse(git, &root, &remote_ref(dev))?
        .ok_or_else(|| format!("no freshly fetched tip for {dev}"))?;
    let trusted = activation_structure(db, git, &repo, &root, &remote, &local)?;
    if !lifecycle_is_current(repo_id, &root, generation) {
        return Err("shared repository changed during fetch; retry".into());
    }
    if protocol_blob(git, &root, &remote)?.is_some() {
        return Ok(ActivationOutcome {
            commit: None,
            pushed: false,
            note: None,
        });
    }
    for participant in &trusted.participants {
        if git_sync::rev_parse(git, &root, &remote_ref(&participant.branch))?.is_none() {
            return Err(format!(
                "{} has no freshly fetched branch",
                participant.login
            ));
        }
    }
    let mut pass = phase_a_main(db, git, &repo, &root, &login, generation, true, false);
    pass.seal_lifecycle_gen(generation);
    let mut sync = SharedSync::empty();
    sync.passes.push(pass);
    sync.finish_inner(db, Some(git), true, Some(repo_id))
        .requested_activation
        .unwrap_or_else(|| Err("shared branches have not converged on a fresh owner sync".into()))
}

fn activation_structure(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    tip: &str,
    local: &ProjectStructure,
) -> Result<ProjectStructure, String> {
    let trusted = fetched_activation_owner(db, git, repo, root, tip)?;
    if trusted.main != local.main || trusted.participants != local.participants {
        return Err("the current owner or participants differ from fetched dev".into());
    }
    Ok(trusted)
}

fn fetched_activation_owner(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    tip: &str,
) -> Result<ProjectStructure, String> {
    let trusted = trusted_owner_structure(db, git, repo, root, tip)?;
    if !db
        .github_login()
        .is_some_and(|login| ss::logins_equal(&login, &trusted.main.login))
    {
        return Err("the current login is not the fetched shared owner".into());
    }
    Ok(trusted)
}

pub(crate) fn verified_rule_owner(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    branch: &str,
    origin_tip: Option<&str>,
) -> Option<String> {
    verified_rule_role(db, git, repo, root, branch, origin_tip, "main")
}

pub(crate) fn verified_rule_role(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    branch: &str,
    origin_tip: Option<&str>,
    role: &str,
) -> Option<String> {
    let login = super::topology::remote_req::rule_proposal_account(db)?.0;
    let state = db.get_shared_state(repo.id).ok()?;
    if (role == "main" && !state.shared_mode) || state.shared_role.as_deref() != Some(role) {
        return None;
    }
    maintenance::verify_bound_origin(git, root, repo.github_name.as_deref()?).ok()?;
    let structure = trusted_owner_structure(db, git, repo, root, origin_tip?).ok()?;
    let actual = ss::derive_role(Some(&structure), Some(&login));
    let expected = if role == "main" {
        Role::Main
    } else {
        Role::Contributor
    };
    (same_branch(&structure.main.dev_branch, branch) && actual == Some(expected)).then_some(login)
}

fn trusted_owner_structure(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    tip: &str,
) -> Result<ProjectStructure, String> {
    let bytes =
        git_sync::show_file_capped(git, root, tip, STRUCTURE_REL_PATH, ss::MAX_STRUCTURE_BYTES)?
            .ok_or("the fetched dev does not contain a shared structure")?;
    let trusted = ss::parse_structure(&bytes)?;
    ss::validate_structure(
        &trusted,
        repo.github_name
            .as_deref()
            .ok_or("the owner repository has no GitHub name")?,
        &ss::AdminVerified::load(db),
    )?;
    Ok(trusted)
}

fn activate_chronology_checked(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    fresh: (&Path, u64, &str, &str),
    manual: bool,
    residue: Option<&activation_retry::Residue>,
) -> Result<ActivationOutcome, String> {
    use crate::sync::edit_clocks::{render_protocol, value_hash, ClockEntry, FILE_KEY};
    let guard = specs_policy_guard(repo_id);
    let _guard = guard.lock().unwrap();
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let root = repo_root(&repo)?;
    let noop = || {
        Ok(ActivationOutcome {
            commit: None,
            pushed: false,
            note: None,
        })
    };
    let (expected, generation, branch, tip) = fresh;
    if expected != root || lifecycle_generation(repo_id, &root) != generation {
        return noop();
    }
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if !state.shared_mode || state.shared_role.as_deref() != Some("main") {
        return Err("only the owner of a shared repo activates the chronology".to_string());
    }
    let Some(structure) = get_repo_structure(db, Some(git), repo_id)? else {
        return Err("no trusted structure".to_string());
    };
    let dev = structure.main.dev_branch.clone();
    if !same_branch(&dev, branch) {
        return noop();
    }
    let dev_ref = local_ref(&dev);
    let dev_tip = git_sync::rev_parse(git, &root, &dev_ref)?
        .ok_or_else(|| format!("the dev branch '{}' does not exist locally", dev))?;
    let upstream = remote_ref(&dev);
    let remote_tip = git_sync::rev_parse(git, &root, &upstream)?
        .ok_or_else(|| format!("no freshly fetched tip for {dev}"))?;
    if tip != remote_tip {
        return noop();
    }
    let trusted = activation_structure(db, git, &repo, &root, &remote_tip, &structure)?;
    if protocol_active_in(git, &root, &[&dev_tip, &remote_tip])? {
        return noop();
    }
    if dev_tip != remote_tip {
        if !manual {
            return noop();
        }
        return Err(format!("{dev} has not converged with its fetched tip"));
    }
    let blockers = version_blockers(git, &root, &remote_tip, &trusted, CHRONOLOGY_MIN_VERSION);
    if !blockers.is_empty() {
        if !manual {
            return noop();
        }
        return Err(format!(
            "not every participant is ready: {}",
            blockers.join("; ")
        ));
    }

    // Union the ledgers of every participant branch known locally — honest
    // pre-activation stamps survive the baseline wherever they were written.
    let mut refs = Vec::new();
    for p in &structure.participants {
        if git_sync::rev_parse(git, &root, &remote_ref(&p.branch))?.is_none() {
            return noop();
        }
        refs.extend([local_ref(&p.branch), remote_ref(&p.branch)]);
    }
    let resolve = || {
        refs.iter()
            .map(|r| git_sync::rev_parse(git, &root, r))
            .collect::<Result<Vec<_>, _>>()
    };
    let snapshot = resolve()?;
    let mut tips: Vec<_> = snapshot
        .iter()
        .flatten()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !tips.contains(&dev_tip) {
        tips.push(dev_tip.clone());
    }
    protocol_active_in(
        git,
        &root,
        &tips.iter().map(String::as_str).collect::<Vec<_>>(),
    )?;
    let now = unix_now();
    let migrate_clocks = clock_migration_allowed(git, &root, &remote_tip, &trusted);
    let src = stamp_src_marker(&dev_tip, "activation");
    let activation_login = db.github_login().unwrap_or_default();
    let file_spec = shared_pathspec(Role::Main, &activation_login, own_share_specs(db, repo_id));
    let dev_files = ls_tree(git, &root, &dev_tip, &file_spec)?;
    if !migrate_clocks {
        if let Some((clock, owners)) = legacy_clock_owners(dev_files.keys())
            .into_iter()
            .find(|(_, owners)| owners.len() > 1)
        {
            let mut diagnostics = Vec::new();
            report_legacy_collision(&mut diagnostics, &clock, &owners);
            return Err(diagnostics.join("; "));
        }
    }
    // Use published histories only. A local participant ref is useful for
    // baseline/convergence checks, but does not grant publication authority.
    let published_tips = std::iter::once(dev_tip.clone())
        .chain(snapshot.iter().skip(1).step_by(2).flatten().cloned())
        .collect();
    let enrolled = std::iter::once(&trusted.main.login)
        .chain(trusted.participants.iter().map(|p| &p.login))
        .map(|login| login.to_ascii_lowercase())
        .collect();
    let replay_before_activation =
        residue.is_some() || version_gte(env!("CARGO_PKG_VERSION"), HISTORY_REPAIR_MIN_VERSION);
    let mut changes = if replay_before_activation {
        let recovery_scope = plumb_pathspec(
            Role::Contributor,
            &activation_login,
            own_share_specs(db, repo_id),
        );
        edit_history::recovery_changes(
            git,
            &root,
            &dev_tip,
            published_tips,
            recovery_scope,
            enrolled,
            migrate_clocks,
            now,
            None,
            false,
        )?
    } else {
        Vec::new()
    };
    let recovered_clocks: BTreeSet<_> = changes
        .iter()
        .map(|change| change.rel_path.clone())
        .collect();
    for rel in IMPORT_FILES {
        let Some(kind) = kind_for_path(rel) else {
            continue;
        };
        let Some(content_bytes) = git_sync::show_file(git, &root, &dev_tip, rel)? else {
            continue;
        };
        let content =
            String::from_utf8(normalize(content_bytes)).map_err(|e| format!("{rel}: {e}"))?;
        let (clock_rel, before, mut union) =
            baseline_union(git, &root, &dev_tip, &tips, rel, migrate_clocks)?;
        if recovered_clocks.contains(Path::new(&clock_rel)) {
            continue;
        }
        union.require_unfrozen(now)?;
        crate::sync::clock_stamp::stamp_file_baseline(kind, &content, &mut union, now, &src);
        let after = union.serialize()?;
        if Some(after.as_bytes()) != before.as_deref() {
            changes.push(FileChange {
                rel_path: PathBuf::from(&clock_rel),
                content: Some(FileContent::Bytes(after.into_bytes())),
            });
        }
    }
    // T-000273: whole-file artifacts present on dev get the same baseline —
    // one live FILE_KEY stamp per artifact. The mirror of the entity rule:
    // an honest live stamp of the same hash is never overwritten, and the
    // activation's convergence semantics canonize what dev holds — a
    // superseded or foreign-winner entry does not protect the key.
    {
        for rel in dev_files.keys() {
            if !uses_whole_file_clock(rel) {
                continue;
            }
            let (clock_rel, before, mut union) =
                baseline_union(git, &root, &dev_tip, &tips, rel, migrate_clocks)?;
            if recovered_clocks.contains(Path::new(&clock_rel)) {
                continue;
            }
            union.require_unfrozen(now)?;
            let content_bytes = cat_blob(git, &root, &dev_files[rel])?;
            let h = value_hash(&content_bytes);
            let honest = union
                .get(FILE_KEY)
                .is_some_and(|e| !e.del && e.h == h && !e.is_quarantined(now));
            if !honest {
                union.stamp(
                    FILE_KEY,
                    ClockEntry {
                        h,
                        t: now,
                        src: src.clone(),
                        del: false,
                    },
                );
            }
            let after = union.serialize()?;
            if Some(after.as_bytes()) != before.as_deref() {
                changes.push(FileChange {
                    rel_path: PathBuf::from(&clock_rel),
                    content: Some(FileContent::Bytes(after.into_bytes())),
                });
            }
        }
    }
    let activated_at = chrono::DateTime::from_timestamp(now, 0)
        .ok_or("invalid activation timestamp")?
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let protocol = render_protocol(&activated_at, &dev_tip);
    changes.push(FileChange {
        rel_path: PathBuf::from(PROTOCOL_PATH),
        content: Some(FileContent::Bytes(protocol.into_bytes())),
    });

    let (_, body) = commit_message(db.github_login().as_deref().unwrap_or(""));
    let msg = format!("{ACTIVATION_SUBJECT}\n\n{body}");
    let sha = git_sync::commit_files_onto_rev(
        git,
        &root,
        &dev_tip,
        &changes,
        &msg,
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )?
    .ok_or("activation produced no change")?;
    if git_sync::rev_parse(git, &root, &upstream)?.as_deref() != Some(remote_tip.as_str())
        || resolve()? != snapshot
    {
        return Err("a fetched tip changed while preparing the baseline; retry after sync".into());
    }
    let install = || {
        if git_sync::rev_parse(git, &root, &upstream)?.as_deref() != Some(remote_tip.as_str())
            || resolve()? != snapshot
        {
            return Err(
                "a fetched tip changed while preparing the baseline; retry after sync".into(),
            );
        }
        if let Some(residue) = residue {
            git_sync::transport::install_activation_at(
                git,
                &root,
                &residue.checkout,
                &dev,
                &dev_tip,
                &sha,
            )
        } else {
            git_sync::transport::install_planned(git, &root, &dev, &dev_tip, &sha)
        }
    };
    let installed = if let Some(residue) = residue {
        let checkout = git_sync::transport::checkout(git, &root, &dev)?;
        if !checkout.as_deref().is_some_and(|p| residue.in_checkout(p)) {
            return Err("activation checkout changed; retry after sync".into());
        }
        residue.with_room(git, install)?
    } else {
        install()?
    };
    if !installed {
        return Err("dev changed while preparing the baseline; retry after sync".into());
    }
    let details = serde_json::json!({"kind": "chronology_activated", "sha": sha});
    if let Err(e) = db.insert_sync_event(
        Some(repo_id),
        "project_sync",
        &activated_at,
        1,
        Some(&details.to_string()),
    ) {
        eprintln!("[shared-sync] chronology activation event for {sha}: {e}");
    }
    let pushed =
        git_sync::push_refs_checked(git, &root, REMOTE, &[(&sha, &dev, Some(&remote_tip))])
            .is_ok_and(|r| {
                r.iter().any(|(b, o)| {
                    b == &dev && matches!(o, PushOutcome::Pushed | PushOutcome::UpToDate)
                })
            });
    Ok(ActivationOutcome {
        commit: Some(sha),
        pushed,
        note: (!pushed).then(|| "the sync will propagate the activation".to_string()),
    })
}

pub fn merge_shared_upstream(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
) -> Result<SharedMergeResult, String> {
    // T-000243 review (tenth pass): the guard spans binding read, merge
    // driver registration, the merge itself AND the status settlement —
    // a repath that landed mid-merge must not let the OLD checkout's
    // result clear the NEW binding's status or bump its generation.
    let guard = specs_policy_guard(repo_id);
    let _guard = guard.lock().unwrap();
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let root = repo_root(&repo)?;
    if !cfg!(test) {
        maintenance::require_published(db, git, &repo, &root)?;
    }
    let cur = current_branch(git, &root)?
        .ok_or_else(|| "HEAD is detached: check out a branch first".to_string())?;
    register_merge_driver(git, &root)?;
    let upstream = remote_ref(&cur);
    let local = git_sync::rev_parse(git, &root, "HEAD")?.ok_or("no local tip")?;
    let remote = git_sync::rev_parse(git, &root, &upstream)?.ok_or("no upstream tip")?;
    // T-000248: the button's merge carries the same participant trailer as
    // the sync's auto-merge — role/login read under this hold, never guessed.
    let role = db
        .get_shared_state(repo_id)
        .map_err(|e| e.to_string())?
        .shared_role
        .as_deref()
        .and_then(|r| match r {
            "contributor" => Some(Role::Contributor),
            "pending" => Some(Role::Pending),
            "main" => Some(Role::Main),
            _ => None,
        })
        .unwrap_or(Role::Main);
    let login = db.github_login().unwrap_or_default();
    // A contributor's merge MUST carry its login in the trailer — an empty
    // one is worse than none (it reads as an unidentified participant).
    if matches!(role, Role::Contributor | Role::Pending) && login.is_empty() {
        return Err("no GitHub login on this install — cannot sign the merge".to_string());
    }
    // T-000260: the same stale-remote gate the pass applies — the manual
    // Merge must never install content the shared timeline already
    // superseded (that would be the bypass `RemoteFileStale` exists to
    // close).
    let pathspec = shared_pathspec(role, &login, own_share_specs(db, repo_id));
    let merge_base = git_sync::merge_base(git, &root, &local, &remote)?;
    let shortcuts = match shortcuts::plan(
        git,
        &root,
        &local,
        &remote,
        merge_base.as_deref(),
        &pathspec,
    ) {
        Ok(plan) => plan,
        Err(error) => {
            if binding_repair_hold(&error)
                && adopt_detached_manual_bindings(
                    git, &root, &cur, &upstream, &local, &remote, &pathspec, role, &login,
                )?
            {
                settle_checked_merge(db, repo_id, &root)?;
                return Ok(SharedMergeResult {
                    outcome: "merged".into(),
                    files: vec![],
                });
            }
            return Err(error);
        }
    };
    if !shortcuts.stale.is_empty() {
        return Err(format!(
            "the remote holds superseded shared content in: {} — it cannot be merged; a sync on a publishing install repairs the remote",
            shortcuts.stale.join(", ")
        ));
    }
    // The same no-op probe the pass applies: a merge whose result is HEAD's
    // own tree AND whose remote-only commits are all this install's own
    // carries nothing — the button reports up_to_date instead of minting a
    // merge commit the detached publication can never push.
    if merge_base.as_deref() == Some(&remote)
        || (shortcuts.corrections.is_empty() && merge_result_is_ours(git, &root, &remote, &login))
    {
        return Ok(SharedMergeResult {
            outcome: "up_to_date".into(),
            files: vec![],
        });
    }
    let msg = sync_merge_msg(role, &login, &upstream);
    let outcome = merge_checked(
        git,
        &root,
        &cur,
        &local,
        &upstream,
        &remote,
        &msg,
        &shortcuts.corrections,
        &shortcuts.whole_file_resolutions,
    )?;
    Ok(match outcome {
        MergeAttempt::UpToDate => SharedMergeResult {
            outcome: "up_to_date".into(),
            files: vec![],
        },
        MergeAttempt::Merged => {
            adopt_remote_re_adds(
                git,
                &root,
                &remote,
                merge_base.as_deref(),
                &pathspec,
                &shortcuts.keep_absent,
            )?;
            // T-000243 review (seventh pass): a successful merge invalidates
            // every pre-merge observation — bump unconditionally, whether or
            // not `needs_manual_merge` was persisted. `root` IS the guarded
            // binding, so the clear and the bump apply to the checkout that
            // was actually merged.
            settle_checked_merge(db, repo_id, &root)?;
            SharedMergeResult {
                outcome: "merged".into(),
                files: vec![],
            }
        }
        MergeAttempt::Conflict { files } => SharedMergeResult {
            outcome: "conflict".into(),
            files,
        },
        MergeAttempt::Failed { reason, .. } => {
            return Err(reason);
        }
    })
}

fn settle_checked_merge(db: &AppDb, repo_id: i64, root: &Path) -> Result<(), String> {
    let st = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if st.shared_status.as_deref() == Some(SharedStatus::NeedsManualMerge.as_str()) {
        let _ = db.set_shared_status(repo_id, None);
    }
    bump_lifecycle_generation(repo_id, root);
    Ok(())
}

pub fn list_join_requests(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo_id: i64,
) -> Result<Vec<JoinRequest>, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let Some(lp) = repo.local_path.as_deref() else {
        return Ok(Vec::new());
    };
    let dev = own_branch_of(db, repo_id);
    Ok(all_join_requests(
        db,
        git,
        Path::new(lp),
        &repo,
        dev.as_deref(),
    ))
}

/// The trusted structure of a shared repo for the UI: the work-tree file, or
/// (for a helper whose join is pending) the owner's copy in the remote refs.
pub fn get_repo_structure(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo_id: i64,
) -> Result<Option<ProjectStructure>, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let (Some(lp), Some(gh)) = (repo.local_path.clone(), repo.github_name.clone()) else {
        return Ok(None);
    };
    let root = PathBuf::from(lp);
    let admins = ss::AdminVerified::load(db);
    if let Some(s) = ss::read_structure_file(&root, &gh, &admins)? {
        return Ok(Some(s));
    }
    let (Some(git), true) = (git, is_git_repo(&root)) else {
        return Ok(None);
    };
    let pinned = ss::read_shared_import(db, repo_id).pinned_dev_branch;
    let owner_is_me = db
        .github_login()
        .is_some_and(|l| ss::repo_owner_is(&gh, &l));
    if owner_is_me {
        return Ok(None);
    }
    Ok(
        match ss::discover_structure(git, &root, &gh, pinned.as_deref(), &admins)? {
            DiscoverOutcome::Found(s, _) => Some(s),
            _ => None,
        },
    )
}

/// Unit separator between the commit time and the trailer values in the log
/// format of `participants_activity`.
const ACTIVITY_SEP: char = '\u{1f}';

/// The newest commit time among the lines of `git log --format=%cI%x1f<trailers>`
/// whose `SDH-Participant` trailer names `login` (case-insensitive). Several
/// trailer values on one line are comma-separated. Malformed lines and
/// unparsable times are skipped.
fn latest_participant_commit(log: &str, login: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    log.lines()
        .filter_map(|line| {
            let (time, trailers) = line.split_once(ACTIVITY_SEP)?;
            if !trailers
                .split(',')
                .any(|t| !t.trim().is_empty() && ss::logins_equal(t.trim(), login))
            {
                return None;
            }
            chrono::DateTime::parse_from_rfc3339(time.trim())
                .ok()
                .map(|t| t.with_timezone(&chrono::Utc))
        })
        .max()
}

/// The last `HISTORY_CAP` commits of `origin/<branch>` as `time<US>trailers`
/// lines; empty when the ref is missing or git fails.
fn activity_log(git: &GitBinary, root: &Path, branch: &str) -> String {
    let cap = format!("-n{}", HISTORY_CAP);
    let rev = format!("{}/{}", REMOTE, branch);
    let Ok(out) = spawn_cmd(&git.0)
        .args([
            "log",
            cap.as_str(),
            "--format=%cI%x1f%(trailers:key=SDH-Participant,valueonly,separator=%x2C)",
            rev.as_str(),
            "--",
        ])
        .current_dir(root)
        .output()
    else {
        return String::new();
    };
    if !out.status.success() {
        return String::new();
    }
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `.sdh/app-versions/<login>.json` = `{"app_version":"<ver>"}\n` — the file's
/// whole contract is the version string: no timestamp, no paths, nothing
/// machine-local. Written only on a bytes change so a steady state never
/// produces commit churn.
fn write_own_app_version(root: &Path, login: &str) -> Result<(), String> {
    let path = root.join(app_version_rel_path(login));
    let body = own_app_version_body();
    if std::fs::read(&path).is_ok_and(|cur| cur == body.as_bytes()) {
        return Ok(());
    }
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).map_err(|e| format!("{}: {}", p.display(), e))?;
    }
    std::fs::write(&path, body.as_bytes()).map_err(|e| format!("{}: {}", path.display(), e))
}

fn own_app_version_body() -> String {
    #[cfg(test)]
    if let Some(version) = maintenance::FIXTURE_WRITER_VERSION.with(|v| v.borrow().clone()) {
        return version;
    }
    format!("{{\"app_version\":\"{}\"}}\n", env!("CARGO_PKG_VERSION"))
}

/// The `app_version` string out of a version file's JSON; `None` for malformed
/// input — a version is reported, never guessed (T-000190).
fn parse_app_version(text: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    v.get("app_version")?.as_str().map(|s| s.to_string())
}

/// `<lowercased login> -> app_version` from `.sdh/app-versions/` at `rev` —
/// typically `refs/remotes/origin/<dev>`, the last known state when offline.
/// An install whose login produced no file (an old binary, a malformed file)
/// is simply absent — the UI shows "unknown", never a guessed version.
fn app_versions_at(git: &GitBinary, root: &Path, rev: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(files) = ls_tree(git, root, rev, &[APP_VERSIONS_REL_DIR.to_string()]) else {
        return out;
    };
    for path in files.keys() {
        let Some(name) = path.rsplit('/').next() else {
            continue;
        };
        let Some(login) = name.strip_suffix(".json") else {
            continue;
        };
        if !ss::is_valid_request_login(login) {
            continue;
        }
        if *path != app_version_rel_path(login) {
            continue;
        }
        let Ok(Some(bytes)) =
            git_sync::show_file_capped(git, root, rev, path, MAX_APP_VERSION_BYTES)
        else {
            continue;
        };
        if let Some(v) = parse_app_version(&String::from_utf8_lossy(&bytes)) {
            out.insert(login.to_ascii_lowercase(), v);
        }
    }
    out
}

/// Owner's view (T-000237): per participant, the time of the newest commit with
/// their `SDH-Participant` trailer on their own branch or on the owner's dev
/// branch, plus (T-000190) the app version their install last published on the
/// dev branch. Does not fetch: the sync does.
pub fn participants_activity(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
) -> Result<Vec<ParticipantActivity>, String> {
    let Some(structure) = get_repo_structure(db, Some(git), repo_id)? else {
        return Ok(Vec::new());
    };
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let Some(lp) = repo.local_path.as_deref() else {
        return Ok(Vec::new());
    };
    let root = Path::new(lp);
    let dev_log = activity_log(git, root, &structure.main.dev_branch);
    let versions = app_versions_at(git, root, &remote_ref(&structure.main.dev_branch));
    let version_of = |login: &str| versions.get(&login.to_ascii_lowercase()).cloned();
    let dev_last = |login: &str| {
        latest_participant_commit(&dev_log, login)
            .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    };
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    // The owner's own install publishes a version file like anyone else.
    rows.push(ParticipantActivity {
        app_version: version_of(&structure.main.login),
        last_at: dev_last(&structure.main.login),
        login: structure.main.login.clone(),
    });
    seen.insert(structure.main.login.to_ascii_lowercase());
    for p in &structure.participants {
        let own_log = activity_log(git, root, &p.branch);
        let last = latest_participant_commit(&own_log, &p.login)
            .into_iter()
            .chain(latest_participant_commit(&dev_log, &p.login))
            .max();
        seen.insert(p.login.to_ascii_lowercase());
        rows.push(ParticipantActivity {
            app_version: version_of(&p.login),
            last_at: last.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            login: p.login.clone(),
        });
    }
    // A pending helper also publishes its version file — its login has a file
    // on dev before it ever appears in `participants`.
    for (login_lower, version) in &versions {
        if seen.contains(login_lower) {
            continue;
        }
        rows.push(ParticipantActivity {
            app_version: Some(version.clone()),
            last_at: dev_last(login_lower),
            login: login_lower.clone(),
        });
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Two installs (an owner and a helper) on two clones of one bare remote, with
/// two in-memory databases, driven in one process. Reused by the integration
/// test of T-000225.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::fs;
    use std::process::Command;
    use tempfile::TempDir;

    pub(in crate::sync) fn recognizes_transport_commit(
        git: &GitBinary,
        root: &Path,
        parent: &str,
        commit: &str,
    ) -> bool {
        commits_are_ours(git, root, commit, Some(parent), true, false).unwrap()
    }

    pub fn gb() -> GitBinary {
        GitBinary(PathBuf::from("git"))
    }

    pub fn g(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git invocation failed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// `g` for commands expected to exit nonzero (a manual merge that
    /// conflicts).
    pub fn g_may_fail(dir: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git invocation failed")
    }

    pub fn configure(dir: &Path) {
        g(dir, &["config", "user.email", "t@example.com"]);
        g(dir, &["config", "user.name", "T"]);
        g(dir, &["config", "core.autocrlf", "false"]);
        g(dir, &["config", "commit.gpgsign", "false"]);
    }

    pub fn write(dir: &Path, rel: &str, content: &str) {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    pub fn task(id: &str) -> String {
        format!("- [ ] {} | task {} | 1 | low | open | 2026-10-01\n", id, id)
    }

    pub fn todo(ids: &[&str]) -> String {
        let mut s = String::from("## v1.0.0 \u{2014} first\n\n");
        for id in ids {
            s.push_str(&task(id));
        }
        s
    }

    pub struct TwoInstalls {
        pub _tmp: TempDir,
        pub origin: PathBuf,
        pub main_dir: PathBuf,
        pub helper_dir: PathBuf,
        pub main_db: AppDb,
        pub helper_db: AppDb,
        pub main_repo: i64,
        pub helper_repo: i64,
        pub project_id: i64,
    }

    impl TwoInstalls {
        /// A file of a ref in the bare remote, `None` when absent.
        pub fn remote_file(&self, rev: &str, path: &str) -> Option<String> {
            let out = Command::new("git")
                .args(["show", &format!("{}:{}", rev, path)])
                .current_dir(&self.origin)
                .output()
                .unwrap();
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        }

        pub fn remote_rev(&self, rev: &str) -> Option<String> {
            let out = Command::new("git")
                .args(["rev-parse", "--verify", "--quiet", rev])
                .current_dir(&self.origin)
                .output()
                .unwrap();
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        }

        pub fn sync_main(&self) -> SharedOutcome {
            sync_once(&self.main_db)
        }

        pub fn sync_helper(&self) -> SharedOutcome {
            sync_once(&self.helper_db)
        }

        pub fn main_status(&self) -> Option<String> {
            self.main_db
                .get_shared_state(self.main_repo)
                .unwrap()
                .shared_status
        }

        pub fn main_status_detail(&self) -> Option<String> {
            self.main_db
                .get_shared_state(self.main_repo)
                .unwrap()
                .shared_status_detail
        }

        pub fn helper_status_detail(&self) -> Option<String> {
            self.helper_db
                .get_shared_state(self.helper_repo)
                .unwrap()
                .shared_status_detail
        }

        pub fn helper_status(&self) -> Option<String> {
            self.helper_db
                .get_shared_state(self.helper_repo)
                .unwrap()
                .shared_status
        }

        /// Owner switches sharing on and syncs once (structure pushed).
        pub fn enable_main(&self) {
            enable_shared_mode(&self.main_db, &gb(), self.main_repo, false).unwrap();
            self.sync_main();
        }

        /// Owner enabled sharing, the helper joined and the owner approved:
        /// the helper is a contributor with the band 500000, on `helper-dev`.
        /// Fast path: the request is made by hand, the approval publishes
        /// itself (T-000254), with one sync (the helper's) instead of the six
        /// of the full flow.
        pub fn make_participant(&self) {
            enable_shared_mode(&self.main_db, &gb(), self.main_repo, false).unwrap();
            write(
                &self.main_dir,
                ".sdh/requests/helper.json",
                "{\"login\":\"helper\",\"branch\":\"helper-dev\"}
",
            );
            approve_join_request(&self.main_db, Some(&gb()), self.main_repo, "helper").unwrap();
            self.sync_helper(); // contributor now
            self.catch_up_main();
        }

        /// The same state reached through real syncs of both installs.
        pub fn make_participant_via_syncs(&self) {
            self.enable_main();
            self.sync_helper(); // pending: the request lands in origin/dev
            self.sync_main(); // the request arrives
            approve_join_request(&self.main_db, Some(&gb()), self.main_repo, "helper").unwrap();
            self.sync_main(); // approval committed + pushed
            self.sync_helper(); // contributor now
            self.catch_up_main();
        }

        /// A contributor's first sync publishes `.sdh/app-versions/<login>.json`
        /// on dev: the owner's clone is a commit behind until it fetches. The
        /// fixture restores the old invariant so a raw push or a disable still
        /// fast-forwards instead of being refused.
        pub fn catch_up_main(&self) {
            g(&self.main_dir, &["fetch", "-q", "origin", "dev"]);
            g(&self.main_dir, &["merge", "-q", "--ff-only", "origin/dev"]);
        }
    }

    pub fn sync_once(db: &AppDb) -> SharedOutcome {
        let git = gb();
        let project = db
            .list_all_repos()
            .unwrap()
            .into_iter()
            .find_map(|r| r.project_id);
        run_phase_a(db, Some(&git), project).finish(db, Some(&git))
    }

    pub fn codes(out: &SharedOutcome) -> Vec<Code> {
        out.issues.iter().map(|i| i.code).collect()
    }

    pub fn two_installs() -> TwoInstalls {
        let tmp = TempDir::new().unwrap();
        let origin = tmp.path().join("origin.git");
        fs::create_dir(&origin).unwrap();
        g(&origin, &["init", "--bare", "-q"]);
        g(&origin, &["symbolic-ref", "HEAD", "refs/heads/dev"]);

        let main_dir = tmp.path().join("main");
        fs::create_dir(&main_dir).unwrap();
        g(&main_dir, &["init", "-q"]);
        g(&main_dir, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(&main_dir);
        g(
            &main_dir,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        write(&main_dir, "README.md", "hello\n");
        g(&main_dir, &["add", "."]);
        g(&main_dir, &["commit", "-q", "-m", "init"]);
        g(&main_dir, &["branch", "master"]);
        g(&main_dir, &["push", "-q", "origin", "dev", "master"]);

        let helper_dir = tmp.path().join("helper");
        g(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--config",
                "core.autocrlf=false",
                "-b",
                "dev",
                origin.to_str().unwrap(),
                helper_dir.to_str().unwrap(),
            ],
        );
        configure(&helper_dir);
        g(&helper_dir, &["checkout", "-q", "-b", "helper-dev"]);

        let main_db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        main_db.set_setting("github_login", "Owner").unwrap();
        let project = main_db.create_project("Acme", None, "standard").unwrap();
        let main_repo = main_db
            .upsert_repository("Owner/api", None, None, None, None, None)
            .map(|r| main_db.bump_repo_id(r.id))
            .unwrap();
        main_db
            .set_repo_local_path(main_repo, Some(main_dir.to_str().unwrap()))
            .unwrap();
        main_db
            .assign_repository(main_repo, Some(project.id), Some("server"))
            .unwrap();
        main_db
            .set_autocommit_branch(main_repo, Some("dev"))
            .unwrap();

        let helper_db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        helper_db.set_setting("github_login", "helper").unwrap();
        let helper_repo = helper_db
            .upsert_repository("Owner/api", None, None, None, None, None)
            .map(|r| helper_db.bump_repo_id(r.id))
            .unwrap();
        helper_db
            .set_repo_local_path(helper_repo, Some(helper_dir.to_str().unwrap()))
            .unwrap();
        helper_db
            .set_autocommit_branch(helper_repo, Some("helper-dev"))
            .unwrap();

        TwoInstalls {
            _tmp: tmp,
            origin,
            main_dir,
            helper_dir,
            main_db,
            helper_db,
            main_repo,
            helper_repo,
            project_id: project.id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn tree_listing_handles_a_large_selection_without_including_neighbors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        g(root, &["init", "-q"]);
        configure(root);
        let expected = ["docs/selected/one.md", "docs/selected/two.md", "other.md"];
        for path in expected.into_iter().chain(["docs/private.md"]) {
            write(root, path, "fixture\n");
        }
        g(root, &["add", "."]);
        g(root, &["commit", "-qm", "fixture"]);

        let mut paths: Vec<_> = (0..400)
            .map(|i| format!("docs/{}/{i}.md", "unmatched".repeat(16)))
            .collect();
        paths[0] = "docs/selected".into();
        paths[200] = "docs/selected/two.md".into();
        paths[399] = "other.md".into();
        let pinned = g(root, &["rev-parse", "HEAD"]);
        let actual = ls_tree_with_modes(&gb(), root, &pinned, &paths).unwrap();
        assert_eq!(
            actual.keys().map(String::as_str).collect::<Vec<_>>(),
            expected
        );
    }

    // ----- T-000227: administrator checks and eligibility ---------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn linked_recipient_catches_up_then_delivers_without_moving_dev() {
        let fx = two_installs();
        let root = &fx.main_dir;
        let branch = "Helper/dev";
        let wt = fx._tmp.path().join("helper handoff");
        let w = wt.to_str().unwrap();
        let before = g(root, &["rev-parse", "HEAD"]);
        g(root, &["worktree", "add", "-qb", branch, w]);
        write(&fx.helper_dir, "delivery", "from helper\n");
        g(&fx.helper_dir, &["add", "delivery"]);
        g(&fx.helper_dir, &["commit", "-qm", "delivery"]);
        g(
            &fx.helper_dir,
            &["push", "-q", "origin", "HEAD:refs/heads/Helper/dev"],
        );
        g(root, &["fetch", "-q", "origin"]);
        let remote = fx.remote_rev(branch).unwrap();
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        let mut pass = new_pass(&repo, root, "Owner");
        let git = gb();
        let path = "docs/server-api/api.md";
        let spec = vec!["docs/server-api".into()];
        let update =
            |pass: &mut RepoPass| settle_recipient(&git, pass, branch, Some(&remote), &spec);
        g(root, &["worktree", "lock", "--reason", "handoff", w]);
        assert!(update(&mut pass).unwrap_err().contains("locked"));
        g(root, &["worktree", "unlock", w]);
        write(&wt, "private", "local\n");
        g(&wt, &["add", "private"]);
        assert!(update(&mut pass).unwrap_err().contains("local changes"));
        assert_eq!(g(&wt, &["rev-parse", "HEAD"]), before);
        assert_eq!(g(&wt, &["show", ":private"]), "local");
        g(&wt, &["stash", "push", "-qm", "keep private change"]);
        update(&mut pass).unwrap();
        assert_eq!(g(&wt, &["rev-parse", "HEAD"]), remote);
        assert_eq!(
            fs::read_to_string(wt.join("delivery")).unwrap(),
            "from helper\n"
        );
        write(root, path, "back to helper\n");
        // As in phase B, dev records the bytes the owner is delivering.
        // Without that history its later edit is indistinguishable from
        // overwriting bytes that only the participant ever held.
        g(root, &["add", path]);
        g(root, &["commit", "-qm", "owner API"]);
        let owner_tip = g(root, &["rev-parse", "HEAD"]);
        assert!(matches!(
            plumb_into_branch(&git, root, branch, &spec, "owner", &[], &None, &mut vec![]).unwrap(),
            BranchCommit::Committed { .. }
        ));
        assert_eq!(
            fs::read_to_string(wt.join(path)).unwrap(),
            "back to helper\n"
        );
        let transport = g(&wt, &["rev-parse", "HEAD"]);
        write(&fx.helper_dir, "second-delivery", "more\n");
        g(&fx.helper_dir, &["add", "second-delivery"]);
        g(&fx.helper_dir, &["commit", "-qm", "second delivery"]);
        g(
            &fx.helper_dir,
            &["push", "-q", "origin", "HEAD:refs/heads/Helper/dev"],
        );
        g(root, &["fetch", "-q", "origin"]);
        let upstream = fx.remote_rev(branch).unwrap();
        pass.driver_ready = true;
        pass.fetched = true;
        settle_recipient(&git, &mut pass, branch, Some(&upstream), &spec).unwrap();
        assert_eq!(
            g(&wt, &["show", "-s", "--format=%P", "HEAD"]),
            format!("{transport} {upstream}")
        );
        pass.recipients = vec![branch.to_string()];
        push_recipients(
            &fx.main_db,
            &git,
            &mut pass,
            Some("dev"),
            &spec,
            &[],
            &None,
            &BTreeSet::new(),
            false,
        );
        assert_eq!(
            fx.remote_file(branch, path).as_deref(),
            Some("back to helper\n")
        );
        assert_eq!(g(root, &["rev-parse", "HEAD"]), owner_tip);
        assert_eq!(g(&wt, &["status", "--porcelain"]), "");
        let published = fx.remote_rev(branch).unwrap();
        write(&wt, "private.rs", "// private\n");
        g(&wt, &["add", "private.rs"]);
        g(&wt, &["commit", "-qm", "personal work"]);
        let private = g(&wt, &["rev-parse", "HEAD"]);
        write(root, path, "accepted\n");
        settle_recipient(&git, &mut pass, branch, Some(&published), &spec).unwrap();
        assert!(pass.detached_only.contains(&branch.to_ascii_lowercase()));
        push_recipients(
            &fx.main_db,
            &git,
            &mut pass,
            Some("dev"),
            &spec,
            &[],
            &None,
            &BTreeSet::new(),
            false,
        );
        assert_eq!(fx.remote_file(branch, path).as_deref(), Some("accepted\n"));
        assert_eq!(
            fx.remote_rev(&format!("{branch}^")).as_deref(),
            Some(published.as_str())
        );
        assert_eq!(fx.remote_file(branch, "private.rs"), None);
        assert!(!g_may_fail(&fx.origin, &["cat-file", "-e", &private])
            .status
            .success());
        assert_eq!(g(&wt, &["rev-parse", "HEAD"]), private);
    }

    fn org_db(login: &str) -> (AppDb, Repository) {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.set_setting("github_login", login).unwrap();
        let repo = db
            .upsert_repository("Acme-Org/web", None, None, None, None, None)
            .unwrap();
        (db, repo)
    }

    #[test]
    fn stale_merge_warning_requires_a_fresh_check_of_its_own_branch() {
        let (db, repo) = org_db("owner");
        let mut pass = new_pass(&repo, Path::new("unused"), "owner");
        let detail = r#"{"branch":"helper/dev","current":false}"#;
        db.set_shared_status_with_detail(repo.id, Some("needs_manual_merge"), Some(detail))
            .unwrap();
        let mut out = SharedOutcome::default();
        pass.note(SharedStatus::FetchFailed, "offline");
        settle_status(&db, &pass, &mut out);
        assert_eq!(
            db.get_shared_state(repo.id)
                .unwrap()
                .shared_status_detail
                .as_deref(),
            Some(detail)
        );
        pass.notes.clear();
        pass.fetched = true;
        pass.checked_merges.insert("dev".into());
        settle_status(&db, &pass, &mut out);
        assert_eq!(
            db.get_shared_state(repo.id)
                .unwrap()
                .shared_status
                .as_deref(),
            Some("needs_manual_merge")
        );
        pass.checked_merges.insert("helper/dev".into());
        settle_status(&db, &pass, &mut out);
        let state = db.get_shared_state(repo.id).unwrap();
        assert_eq!(
            (state.shared_status, state.shared_status_detail),
            (None, None)
        );
    }

    #[test]
    fn a_pass_asks_for_admin_checks_only_when_main_is_not_the_owner() {
        let (_db, repo) = org_db("boss");
        let root = PathBuf::from("unused");
        let mut pass = new_pass(&repo, &root, "boss");
        // trusted by ownership: nothing rests on the API
        pass.ask_admin_check("Owner/web", "owner");
        assert!(pass.admin_checks.is_empty());
        // not the owner: asked once, however often and in whatever case
        pass.ask_admin_check("Acme-Org/web", "boss");
        pass.ask_admin_check("acme-org/WEB", "BOSS");
        pass.ask_admin_check("Acme-Org/web", "second-admin");
        let asked: Vec<_> = pass
            .admin_checks
            .iter()
            .map(|c| (c.repo.as_str(), c.login.as_str()))
            .collect();
        assert_eq!(
            asked,
            vec![("Acme-Org/web", "boss"), ("Acme-Org/web", "second-admin")]
        );
    }

    #[test]
    fn preflight_refuses_a_non_owner_without_a_verification() {
        let (db, repo) = org_db("boss");
        let err = shared_mode_preflight(&db, &gb(), repo.id).unwrap_err();
        assert!(err.contains("repo owner or an administrator"), "{}", err);
        // a non-admin answer changes nothing
        ss::record_admin_verification(&db, "Acme-Org/web", "boss", false).unwrap();
        assert!(shared_mode_preflight(&db, &gb(), repo.id)
            .unwrap_err()
            .contains("repo owner or an administrator"));
        // a verified admin gets past the eligibility check (and meets the next
        // requirement, the missing local checkout)
        ss::record_admin_verification(&db, "Acme-Org/web", "boss", true).unwrap();
        let err = shared_mode_preflight(&db, &gb(), repo.id).unwrap_err();
        assert!(!err.contains("administrator"), "{}", err);
    }

    #[test]
    fn preflight_does_not_ask_the_owner_for_a_verification() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.set_setting("github_login", "Owner").unwrap();
        let repo = db
            .upsert_repository("owner/api", None, None, None, None, None)
            .unwrap();
        let err = shared_mode_preflight(&db, &gb(), repo.id).unwrap_err();
        assert!(!err.contains("administrator"), "{}", err);
    }

    // ----- T-000227: an organization's repo (git, ignored) -------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_org_repo_is_shared_only_through_the_admin_verification() {
        let fx = two_installs();
        fx.main_db.set_setting("github_login", "boss").unwrap();
        for (db, id) in [(&fx.main_db, fx.main_repo), (&fx.helper_db, fx.helper_repo)] {
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE repositories SET github_name = 'Acme-Org/api' WHERE id = ?1",
                    [id],
                )
                .unwrap();
        }
        let boss = AdminCheck {
            repo: "Acme-Org/api".into(),
            login: "boss".into(),
        };

        // The main cannot switch sharing on until GitHub says he is an admin.
        let err = enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap_err();
        assert!(err.contains("administrator"), "{}", err);
        ss::record_admin_verification(&fx.main_db, "Acme-Org/api", "boss", true).unwrap();
        enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap();
        // His sync asks to re-verify him, and pushes the structure.
        let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
        assert_eq!(shared.admin_checks, vec![boss.clone()]);
        shared.finish(&fx.main_db, Some(&gb()));
        assert!(fx.remote_file("dev", ".sdh/project.json").is_some());

        // The helper's install does not trust the file yet, and names whom to ask.
        let probe = probe_role_less(&fx.helper_db, Some(&gb()));
        assert_eq!(probe.admin_checks, vec![boss.clone()]);
        probe.finish(&fx.helper_db, Some(&gb()));
        assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));
        let st = fx.helper_db.get_shared_state(fx.helper_repo).unwrap();
        assert_eq!(st.shared_role, None);

        // A non-admin answer changes nothing.
        ss::record_admin_verification(&fx.helper_db, "Acme-Org/api", "boss", false).unwrap();
        let probe = probe_role_less(&fx.helper_db, Some(&gb()));
        probe.finish(&fx.helper_db, Some(&gb()));
        assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));

        // Verified: the structure is trusted, the helper is a pending joiner,
        // and the check is still asked for on every sync.
        ss::record_admin_verification(&fx.helper_db, "Acme-Org/api", "boss", true).unwrap();
        let probe = probe_role_less(&fx.helper_db, Some(&gb()));
        assert_eq!(probe.admin_checks, vec![boss.clone()]);
        probe.finish(&fx.helper_db, Some(&gb()));
        let st = fx.helper_db.get_shared_state(fx.helper_repo).unwrap();
        assert_eq!(st.shared_role.as_deref(), Some("pending"));

        // Revoked: the next sync does not trust the file any more.
        ss::record_admin_verification(&fx.helper_db, "Acme-Org/api", "boss", false).unwrap();
        let out = fx.sync_helper();
        assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));
        drop(out);
    }

    // ----- participants activity (T-000237) --------------------------------

    fn ts(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn activity_takes_the_newest_commit_of_the_login() {
        let log = "2026-10-20T10:00:00+00:00\u{1f}helper\n\
                   2026-10-22T10:00:00+00:00\u{1f}helper\n\
                   2026-10-21T10:00:00+00:00\u{1f}helper\n";
        assert_eq!(
            latest_participant_commit(log, "helper"),
            Some(ts("2026-10-22T10:00:00Z"))
        );
    }

    #[test]
    fn activity_ignores_commits_of_another_login_and_empty_trailers() {
        let log = "2026-10-25T10:00:00+00:00\u{1f}someone-else\n\
                   2026-10-24T10:00:00+00:00\u{1f}\n\
                   2026-10-20T10:00:00+00:00\u{1f}helper\n";
        assert_eq!(
            latest_participant_commit(log, "helper"),
            Some(ts("2026-10-20T10:00:00Z"))
        );
        assert_eq!(latest_participant_commit(log, "nobody"), None);
    }

    #[test]
    fn activity_login_is_case_insensitive_and_handles_several_trailers() {
        let log = "2026-10-20T10:00:00+00:00\u{1f}Other,HeLPer\n";
        assert_eq!(
            latest_participant_commit(log, "helper"),
            Some(ts("2026-10-20T10:00:00Z"))
        );
    }

    #[test]
    fn activity_converts_offsets_before_comparing() {
        // 12:00+05:00 is 07:00Z, earlier than 10:00Z.
        let log = "2026-10-20T12:00:00+05:00\u{1f}helper\n\
                   2026-10-20T10:00:00+00:00\u{1f}helper\n";
        assert_eq!(
            latest_participant_commit(log, "helper"),
            Some(ts("2026-10-20T10:00:00Z"))
        );
    }

    #[test]
    fn activity_skips_malformed_lines_and_empty_output() {
        let log = "garbage without separator\n\
                   not-a-time\u{1f}helper\n\
                   \n\
                   2026-10-20T10:00:00+00:00\u{1f}helper\n";
        assert_eq!(
            latest_participant_commit(log, "helper"),
            Some(ts("2026-10-20T10:00:00Z"))
        );
        assert_eq!(latest_participant_commit("", "helper"), None);
    }

    #[test]
    fn activity_over_two_refs_is_the_maximum() {
        let own = "2026-10-20T10:00:00+00:00\u{1f}helper\n";
        let dev = "2026-10-23T10:00:00+00:00\u{1f}helper\n";
        let last = latest_participant_commit(own, "helper")
            .into_iter()
            .chain(latest_participant_commit(dev, "helper"))
            .max();
        assert_eq!(last, Some(ts("2026-10-23T10:00:00Z")));
    }

    // ----- managed blocks -------------------------------------------------

    const GITIGNORE_TMPL: &str = include_str!("../../templates/_global/.gitignore.tmpl");
    const GITATTRIBUTES_TMPL: &str = include_str!("../../templates/_global/.gitattributes.tmpl");

    #[test]
    fn gitignore_block_for_a_shared_repo_drops_exactly_the_shared_paths() {
        // A non-shared repo keeps the template, whatever the policy would be.
        assert_eq!(
            gitignore_template_for(GITIGNORE_TMPL, false, true),
            GITIGNORE_TMPL
        );
        assert_eq!(
            gitignore_template_for(GITIGNORE_TMPL, false, false),
            GITIGNORE_TMPL
        );
        let shared = gitignore_template_for(GITIGNORE_TMPL, true, true);
        for line in SHARED_UNIGNORED_LINES {
            assert!(
                GITIGNORE_TMPL.lines().any(|l| l.trim() == *line),
                "template lacks {}",
                line
            );
            assert!(
                !shared.lines().any(|l| l.trim() == *line),
                "{} must not be ignored in a shared repo",
                line
            );
        }
        for kept in [".env", "/CLAUDE.*", ".claude/", "docs/project.md"] {
            assert!(
                shared.lines().any(|l| l.trim() == kept),
                "{} must stay",
                kept
            );
        }
        // T-000243: opted out of specs, the shared render keeps ignoring the
        // folder (the template line survives the shared drop). T-000247: the
        // same gate covers the codex mirror root.
        let off = gitignore_template_for(GITIGNORE_TMPL, true, false);
        assert!(off.lines().any(|l| l.trim() == "docs/superpowers/"));
        assert!(off.lines().any(|l| l.trim() == "docs/codex/"));
        assert!(!off.lines().any(|l| l.trim() == "docs/sdh_skills/"));
    }

    #[test]
    fn gitattributes_block_gets_merge_sdh_only_when_shared() {
        assert_eq!(
            gitattributes_template_for(GITATTRIBUTES_TMPL, false),
            GITATTRIBUTES_TMPL
        );
        let shared = gitattributes_template_for(GITATTRIBUTES_TMPL, true);
        for line in SHARED_ATTRIBUTE_LINES {
            assert!(shared.lines().any(|l| l == *line), "{}", line);
        }
        assert!(shared.contains("* text=auto eol=lf"));
    }

    #[test]
    fn rendered_gitignore_block_is_stable_on_rewrite() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tpl = gitignore_template_for(GITIGNORE_TMPL, true, true);
        assert!(crate::sync::sync_gitignore_section(&tpl, tmp.path()).unwrap());
        let first = fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
        assert!(!first.contains("docs/todo.md"));
        // T-000247: the codex line left the shared render too (flag on).
        assert!(!first.contains("docs/codex/"));
        // The other install renders the same text: nothing is rewritten.
        assert!(!crate::sync::sync_gitignore_section(&tpl, tmp.path()).unwrap());
        assert_eq!(
            first,
            fs::read_to_string(tmp.path().join(".gitignore")).unwrap()
        );
    }

    // ----- T-000243: the specs policy in the managed render -------------------

    /// Off must guarantee the ignore even when the custom (or empty) template
    /// lacks the line; on with an empty template must not leave a stale managed
    /// ignore rule behind. The user's own block is preserved throughout.
    #[test]
    fn off_render_ensures_the_specs_ignore_with_custom_and_empty_templates() {
        // A custom template without the lines: the off render carries both
        // gated folders anyway (T-000247).
        let custom = gitignore_template_for("target\nnode_modules\n", true, false);
        assert!(custom.lines().any(|l| l.trim() == "docs/superpowers/"));
        assert!(custom.lines().any(|l| l.trim() == "docs/codex/"));
        // An empty template: the managed render is exactly the ensured rules.
        assert_eq!(
            gitignore_template_for("", true, false),
            "docs/superpowers/\ndocs/codex/"
        );
        // On with an empty template renders nothing at all.
        assert_eq!(gitignore_template_for("", true, true), "");
        // A non-shared repo is untouched, whatever the policy.
        assert_eq!(gitignore_template_for("", false, false), "");

        // The whole on/off/on cycle over a user .gitignore: the managed state
        // follows the flag every time and the user's lines survive.
        let tmp = tempfile::TempDir::new().unwrap();
        fs::write(tmp.path().join(".gitignore"), "# mine\n*.log\n").unwrap();
        let on = gitignore_template_for(GITIGNORE_TMPL, true, true);
        let off = gitignore_template_for(GITIGNORE_TMPL, true, false);
        assert!(crate::sync::sync_gitignore_section(&on, tmp.path()).unwrap());
        let text_on = fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
        assert!(!text_on.contains("docs/superpowers/"));
        assert!(text_on.contains("# mine") && text_on.contains("*.log"));

        assert!(crate::sync::sync_gitignore_section(&off, tmp.path()).unwrap());
        let text_off = fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
        assert_eq!(
            text_off.matches("docs/superpowers/").count(),
            1,
            "off keeps exactly one ignore of the folder:\n{}",
            text_off
        );
        assert!(text_off.contains("# mine") && text_off.contains("*.log"));
        // Re-rendering the same policy is idempotent.
        assert!(!crate::sync::sync_gitignore_section(&off, tmp.path()).unwrap());

        assert!(crate::sync::sync_gitignore_section(&on, tmp.path()).unwrap());
        let back_on = fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
        assert!(!back_on.contains("docs/superpowers/"));
        assert!(back_on.contains("# mine") && back_on.contains("*.log"));
    }

    /// The empty-template corner of the same contract: a managed block written
    /// by an off render is removed when the policy turns on and the custom
    /// template renders nothing — off → on must not keep the stale rule.
    #[test]
    fn an_empty_template_does_not_keep_a_stale_managed_specs_rule() {
        let tmp = tempfile::TempDir::new().unwrap();
        // off: the ensured rule lands in the managed block
        assert!(crate::sync::sync_gitignore_section(
            &gitignore_template_for("", true, false),
            tmp.path()
        )
        .unwrap());
        assert_eq!(
            fs::read_to_string(tmp.path().join(".gitignore")).unwrap(),
            "# --- solo-dev-hub:begin ---\ndocs/superpowers/\ndocs/codex/\n# --- solo-dev-hub:end ---\n"
        );
        // on with the same empty template: the block is gone, not kept
        assert!(crate::sync::sync_gitignore_section(
            &gitignore_template_for("", true, true),
            tmp.path()
        )
        .unwrap());
        assert_eq!(
            fs::read_to_string(tmp.path().join(".gitignore")).unwrap(),
            ""
        );
        // and an absent file stays absent
        let fresh = tempfile::TempDir::new().unwrap();
        assert!(!crate::sync::sync_gitignore_section(
            &gitignore_template_for("", true, true),
            fresh.path()
        )
        .unwrap());
        assert!(!fresh.path().join(".gitignore").exists());
    }

    /// The setter's authority: the owner and a verified administrator may flip
    /// the flag; a contributor, a pending helper and an unknown login are
    /// refused — the same trust rule as enabling sharing. T-000243 review: the
    /// ROLE is refused before the CAPABILITY, so even a verified administrator
    /// of the organization cannot flip the policy of a repo this install
    /// participates in as a contributor / pending helper.
    #[test]
    fn the_specs_switch_is_stored_for_the_owner_or_a_verified_admin_only() {
        // The owner of the repo.
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.set_setting("github_login", "Owner").unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        set_repo_share_specs(&db, repo.id, false).unwrap();
        assert!(!db.get_shared_state(repo.id).unwrap().share_specs);
        set_repo_share_specs(&db, repo.id, true).unwrap();
        assert!(db.get_shared_state(repo.id).unwrap().share_specs);

        // A verified administrator of an organization's repo may too.
        let (org_db, org_repo) = org_db("boss");
        let err = set_repo_share_specs(&org_db, org_repo.id, false).unwrap_err();
        assert!(err.contains("repo owner or an administrator"), "{}", err);
        ss::record_admin_verification(&org_db, "Acme-Org/web", "boss", true).unwrap();
        set_repo_share_specs(&org_db, org_repo.id, false).unwrap();
        assert!(!org_db.get_shared_state(org_repo.id).unwrap().share_specs);

        // T-000243 review: the same verified administrator is refused while
        // this install's ROLE in that repo is contributor or pending — the
        // capability alone is not the contract, and the role is checked first.
        // (The stored value is false by now, so a refused `true` proves that
        // nothing was written.)
        for role in ["contributor", "pending"] {
            org_db.set_shared_role(org_repo.id, Some(role)).unwrap();
            let err = set_repo_share_specs(&org_db, org_repo.id, true).unwrap_err();
            assert!(err.contains("participates in Acme-Org/web as a"), "{}", err);
            assert!(!org_db.get_shared_state(org_repo.id).unwrap().share_specs);
        }
        // Back on the owner's side of the role, the same admin may set it.
        org_db.set_shared_role(org_repo.id, Some("main")).unwrap();
        set_repo_share_specs(&org_db, org_repo.id, false).unwrap();
        assert!(!org_db.get_shared_state(org_repo.id).unwrap().share_specs);

        // A contributor (a helper on somebody else's repo) and a pending
        // helper are refused; nothing is stored either way.
        let helper = AppDb::new(PathBuf::from(":memory:")).unwrap();
        helper.set_setting("github_login", "helper").unwrap();
        helper
            .upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let hrepo = helper.get_repository_by_name("Owner/api").unwrap();
        helper
            .set_shared_role(hrepo.id, Some("contributor"))
            .unwrap();
        assert!(set_repo_share_specs(&helper, hrepo.id, false).is_err());
        helper.set_shared_role(hrepo.id, Some("pending")).unwrap();
        assert!(set_repo_share_specs(&helper, hrepo.id, true).is_err());
        assert!(helper.get_shared_state(hrepo.id).unwrap().share_specs);

        // An unknown login is refused before anything is checked.
        let no_login = AppDb::new(PathBuf::from(":memory:")).unwrap();
        no_login
            .upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let nrepo = no_login.get_repository_by_name("Owner/api").unwrap();
        let err = set_repo_share_specs(&no_login, nrepo.id, false).unwrap_err();
        assert!(err.contains("unknown"), "{}", err);
        // A repo without a GitHub name has no specs policy at all.
        no_login.set_setting("github_login", "Owner").unwrap();
        no_login
            .upsert_repository("local-only", None, None, None, None, None)
            .unwrap();
        let local = no_login.get_repository_by_name("local-only").unwrap();
        assert!(set_repo_share_specs(&no_login, local.id, false).is_err());
    }

    /// `effective_share_specs`: the owner's own stored setting wins on the
    /// owner's install; a helper's install takes the owner's published flag
    /// for THIS repo from the validated structure, defaulting to on. A
    /// structure that IS present but unusable is an error (see the test below),
    /// never a silent `on`.
    #[test]
    fn effective_specs_follow_the_owner_db_on_main_and_the_structure_on_helpers() {
        // Owner: its own DB row, even when the (stale) structure says else.
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.set_setting("github_login", "Owner").unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        db.set_shared_mode(repo.id, true).unwrap();
        db.set_shared_role(repo.id, Some("main")).unwrap();
        let mut st = sample_structure();
        st.repos[0].share_specs = Some(true);
        assert!(effective_share_specs(&db, &repo, Some(&st)).unwrap());
        db.set_repo_share_specs(repo.id, false).unwrap();
        assert!(!effective_share_specs(&db, &repo, Some(&st)).unwrap());

        // Helper: the flag comes from the structure, per repo; a repo the
        // structure does not list means the default on.
        let helper = AppDb::new(PathBuf::from(":memory:")).unwrap();
        helper.set_setting("github_login", "helper").unwrap();
        helper
            .upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let hrepo = helper.get_repository_by_name("Owner/api").unwrap();
        helper
            .set_shared_role(hrepo.id, Some("contributor"))
            .unwrap();
        // The helper's own DB is irrelevant — even an explicit local off.
        helper.set_repo_share_specs(hrepo.id, false).unwrap();
        let mut on_struct = sample_structure();
        on_struct.repos[0].share_specs = Some(true);
        assert!(effective_share_specs(&helper, &hrepo, Some(&on_struct)).unwrap());
        let mut off_struct = sample_structure();
        off_struct.repos[0].share_specs = Some(false);
        assert!(!effective_share_specs(&helper, &hrepo, Some(&off_struct)).unwrap());
        let mut legacy = sample_structure();
        legacy.repos[0].share_specs = None; // legacy structure: default on
        assert!(effective_share_specs(&helper, &hrepo, Some(&legacy)).unwrap());
        // No structure at all: the default on.
        assert!(effective_share_specs(&helper, &hrepo, None).unwrap());
    }

    /// T-000243 review: a work-tree structure that IS present but cannot be
    /// used (malformed JSON, a wrong field type) is an error — the callers
    /// block the render / commit on it instead of guessing `on`, which would
    /// publish specs nobody opted in to. An absent file keeps the default on.
    #[test]
    fn an_unreadable_worktree_structure_is_an_error_not_a_silent_on() {
        let helper = AppDb::new(PathBuf::from(":memory:")).unwrap();
        helper.set_setting("github_login", "helper").unwrap();
        helper
            .upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let hrepo = helper.get_repository_by_name("Owner/api").unwrap();
        helper
            .set_shared_role(hrepo.id, Some("contributor"))
            .unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        helper
            .set_repo_local_path(hrepo.id, Some(dir.path().to_str().unwrap()))
            .unwrap();
        // The row is re-read: the policy resolver looks at the repo's own
        // `local_path`, which was empty when the row above was fetched.
        let hrepo = helper.get_repository_by_name("Owner/api").unwrap();
        // No file at all: the legacy default on.
        assert!(effective_share_specs(&helper, &hrepo, None).unwrap());
        // Malformed JSON in the trusted place: an error.
        write(dir.path(), ".sdh/project.json", "{ not json");
        let err = effective_share_specs(&helper, &hrepo, None).unwrap_err();
        assert!(err.contains("invalid JSON"), "{}", err);
        // A wrong field type is the same refusal, not a fallback (the spec:
        // «неверный тип — ошибка, не fallback on»).
        write(
            dir.path(),
            ".sdh/project.json",
            "{\"format\":1,\"project\":{\"name\":\"Acme\",\"type\":\"standard\"},\
             \"main\":{\"login\":\"Owner\",\"dev_branch\":\"dev\"},\
             \"repos\":[{\"github\":\"Owner/api\",\"role\":\"server\",\
             \"share_specs\":\"yes\"}],\"microservices\":[],\"participants\":[]}",
        );
        let err = effective_share_specs(&helper, &hrepo, None).unwrap_err();
        assert!(err.contains("invalid JSON"), "{}", err);
        // T-000243 review (second pass): an explicit `null` is a wrong type,
        // not "absent" — the default-on is granted only to a MISSING field,
        // so this must be the same refusal, never a silent on.
        write(
            dir.path(),
            ".sdh/project.json",
            "{\"format\":1,\"project\":{\"name\":\"Acme\",\"type\":\"standard\"},\
             \"main\":{\"login\":\"Owner\",\"dev_branch\":\"dev\"},\
             \"repos\":[{\"github\":\"Owner/api\",\"role\":\"server\",\
             \"share_specs\":null}],\"microservices\":[],\"participants\":[]}",
        );
        let err = effective_share_specs(&helper, &hrepo, None).unwrap_err();
        assert!(err.contains("share_specs"), "{}", err);
        assert!(err.contains("null"), "{}", err);
        // And an untrusted source (a main this install cannot verify) is not a
        // policy either: still an error, never `on`.
        write(
            dir.path(),
            ".sdh/project.json",
            "{\"format\":1,\"project\":{\"name\":\"Acme\",\"type\":\"standard\"},\
             \"main\":{\"login\":\"stranger\",\"dev_branch\":\"dev\"},\
             \"repos\":[{\"github\":\"Owner/api\",\"role\":\"server\",\"share_specs\":true}],\
             \"microservices\":[],\"participants\":[]}",
        );
        let err = effective_share_specs(&helper, &hrepo, None).unwrap_err();
        assert!(err.contains("stranger"), "{}", err);
    }

    // ----- T-000243 review: the setter cannot interleave with phase B ---------

    /// The per-repo policy guard really excludes: while a sync's policy section
    /// holds it, `set_repo_share_specs` (a Tauri command on another thread) is
    /// not answered, and it completes as soon as the section is over. This is
    /// the lock the two interleavings below rely on.
    #[test]
    fn the_specs_setter_waits_for_the_syncs_policy_section() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.set_setting("github_login", "Owner").unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        db.set_shared_mode(repo.id, true).unwrap();
        let guard = specs_policy_guard(repo.id);
        let held = guard.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let _ = tx.send(set_repo_share_specs(&db, repo.id, false));
            });
            assert!(
                rx.recv_timeout(Duration::from_millis(500)).is_err(),
                "the setter must not be acknowledged while the policy section runs"
            );
            drop(held);
            assert!(rx.recv_timeout(Duration::from_secs(30)).is_ok());
        });
        assert!(!db.get_shared_state(repo.id).unwrap().share_specs);
    }

    /// Interleaving (a) — the setter arrives while phase B is already inside
    /// its policy section: the guard forces one of the two orders, so the pass
    /// that resolved `on` commits the WHOLE policy coherently (the spec travels,
    /// the structure publishes on) and only then is the off acknowledged. No
    /// half-applied state is ever observable.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_specs_toggle_mid_phase_b_commits_the_old_policy_then_persists_off() {
        let fx = two_installs();
        fx.make_participant();
        write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
        install_phase_b_policy_probe(fx.main_repo, &fx.main_dir, entered_tx, release_rx);

        let out = std::thread::scope(|s| {
            // Phase B of the sync runs here; inside its policy section it hands
            // the repo id over and waits for the release.
            let sync = s.spawn(|| fx.sync_main());
            let in_section = entered_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("phase B never entered its policy section (the probe did not fire)");
            assert_eq!(in_section, fx.main_repo);
            // The OFF setter starts while phase B is inside the section: the
            // guard is held, so it cannot be acknowledged until the section
            // (structure publish, pathspec commits) is over.
            let setter = s.spawn(|| set_repo_share_specs(&fx.main_db, fx.main_repo, false));
            release_tx.send(1).unwrap();
            let out = sync.join().unwrap();
            assert!(
                setter.join().unwrap().is_ok(),
                "the setter must finish right after the policy section"
            );
            out
        });
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        // The whole ON policy of that pass landed ...
        assert!(fx
            .remote_file("dev", "docs/superpowers/specs/x.md")
            .is_some());
        assert!(fx
            .remote_file("dev", ".sdh/project.json")
            .unwrap()
            .contains("\"share_specs\": true"));
        // ... and the off is persisted after it: one coherent order, no
        // half-on pass and no half-off commit.
        assert!(
            !fx.main_db
                .get_shared_state(fx.main_repo)
                .unwrap()
                .share_specs
        );
        // The next pass follows the new flag alone.
        fx.sync_main();
        write(&fx.main_dir, "docs/superpowers/specs/after.md", "# after\n");
        fx.sync_main();
        assert_eq!(
            fx.remote_file("dev", "docs/superpowers/specs/after.md"),
            None,
            "after the off, a new spec must not travel"
        );
        assert!(fx
            .remote_file("dev", "docs/superpowers/specs/x.md")
            .is_some());
    }

    /// Interleaving (b) — the setter completes first: every policy-sensitive
    /// step of the sync that follows sees the new flag, so a spec that exists
    /// already stays local and nothing is published with the old `on`.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_specs_toggle_before_phase_b_is_seen_by_the_whole_pass() {
        let fx = two_installs();
        fx.make_participant();
        write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
        // No warning note: this repo is already shared, but its `.gitignore`
        // carries no user rule that hides the folder.
        assert!(set_repo_share_specs(&fx.main_db, fx.main_repo, false)
            .unwrap()
            .is_none());
        let out = fx.sync_main();
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert_eq!(fx.remote_file("dev", "docs/superpowers/specs/x.md"), None);
        // The published structure carries the off the helper will accept.
        assert!(fx
            .remote_file("dev", ".sdh/project.json")
            .unwrap()
            .contains("\"share_specs\": false"));
    }

    /// T-000243 review (second pass): `approve_join_request` and
    /// `enable_shared_mode` also write the policy-bearing structure, so they
    /// take the same per-repo guard as phase B and the specs setter. The
    /// deterministic order (the probe parks phase B inside its policy
    /// section): phase B (still ON, without the new participant) → the
    /// approval (adds `helper2`) → the OFF setter → one more sync. Whatever
    /// order the queued writers wake in, nothing COMMITTED after the OFF save
    /// says on again, and the approval is never clobbered by phase B's stale
    /// structure snapshot. Without the guard the approval ran to completion
    /// DURING the parked section and phase B's rebuild (from the phase-A
    /// snapshot) silently dropped the new participant — the blocking
    /// assertions below fail without it.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_approval_and_a_specs_toggle_never_publish_a_stale_on_structure() {
        let fx = two_installs();
        fx.make_participant();
        // A second helper asks to join; the request waits in the owner's tree.
        write(
            &fx.main_dir,
            ".sdh/requests/helper2.json",
            "{\"login\":\"helper2\",\"branch\":\"helper2-dev\"}\n",
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
        install_phase_b_policy_probe(fx.main_repo, &fx.main_dir, entered_tx, release_rx);
        let (ap_tx, ap_rx) = std::sync::mpsc::channel();
        let (en_tx, en_rx) = std::sync::mpsc::channel();

        std::thread::scope(|s| {
            let sync = s.spawn(|| fx.sync_main());
            let in_section = entered_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("phase B never entered its policy section (the probe did not fire)");
            assert_eq!(in_section, fx.main_repo);
            // Both structure writers queue on the guard phase B holds.
            s.spawn(|| {
                let _ = ap_tx.send(approve_join_request(
                    &fx.main_db,
                    Some(&gb()),
                    fx.main_repo,
                    "helper2",
                ));
            });
            s.spawn(|| {
                let _ = en_tx.send(enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false));
            });
            assert!(
                ap_rx.recv_timeout(Duration::from_millis(500)).is_err(),
                "the approval must wait for the per-repo policy guard"
            );
            assert!(
                en_rx.recv_timeout(Duration::from_millis(500)).is_err(),
                "enable must wait for the per-repo policy guard"
            );
            release_tx.send(1).unwrap();
            let out = sync.join().unwrap();
            assert!(out.issues.is_empty(), "{:?}", out.issues);
            assert!(
                ap_rx.recv_timeout(Duration::from_secs(60)).unwrap().is_ok(),
                "the approval must finish right after the policy section"
            );
            assert!(
                en_rx.recv_timeout(Duration::from_secs(60)).unwrap().is_ok(),
                "enable must finish right after the policy section"
            );
        });
        // The OFF save happens after the guarded writers: whatever they wrote,
        // the next pass publishes the new policy coherently — a stale ON
        // structure is never committed after the save.
        assert!(set_repo_share_specs(&fx.main_db, fx.main_repo, false)
            .unwrap()
            .is_none());
        let out = fx.sync_main();
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
        assert!(
            published.contains("\"share_specs\": false"),
            "the structure committed after the OFF save must be off:\n{}",
            published
        );
        assert!(
            published.contains("helper2"),
            "the approval must survive the interleaving:\n{}",
            published
        );
    }

    /// T-000243 review (third pass), ordering (a): phase A captures the pass;
    /// the approval — a writer of the policy-bearing structure — completes
    /// BETWEEN the phases (it takes the same per-repo guard, but only for its
    /// own run; phase B is driven directly here, `run_phase_a` then `finish`).
    /// Phase B used to rebuild the structure from the phase-A snapshot and
    /// re-publish it, silently dropping the participant the approval added;
    /// under the revalidation it re-reads the work-tree file the approval
    /// wrote and publishes the approval instead.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_approval_between_phase_a_and_phase_b_survives_phase_b() {
        let fx = two_installs();
        fx.make_participant();
        // A second helper asks to join; the request waits in the owner's tree.
        write(
            &fx.main_dir,
            ".sdh/requests/helper2.json",
            "{\"login\":\"helper2\",\"branch\":\"helper2-dev\"}\n",
        );

        // Phase A runs to completion and captures the OLD participant list.
        let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
        // The approval lands between the phases.
        approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper2").unwrap();
        let approved =
            fs::read_to_string(fx.main_dir.join(".sdh/project.json")).unwrap_or_default();
        assert!(approved.contains("helper2"), "{}", approved);

        // The deferred phase B publishes the approval, never clobbers it.
        let out = shared.finish(&fx.main_db, Some(&gb()));
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
        assert!(
            published.contains("helper2"),
            "the approval must survive phase B:\n{}",
            published
        );
        // and the request file of the approved participant stays gone
        assert!(!fx.main_dir.join(".sdh/requests/helper2.json").exists());
    }

    /// T-000254: the approval publishes itself — the participant lands on
    /// `origin/<dev>` and its request file is pruned WITHOUT a follow-up sync.
    /// The pre-T-000254 contract ("the next sync commits it") let an approval
    /// sit local indefinitely once auto-sync was off — DmLab2026's live case.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_approval_publishes_without_waiting_for_a_sync() {
        let fx = two_installs();
        fx.enable_main();
        fx.sync_helper(); // pending: the request lands in origin/dev
        fx.sync_main(); // the request arrives locally

        let res = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
        assert!(res.published, "{:?}", res.note);
        let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
        assert!(
            published.contains("helper"),
            "the approval must be on origin/dev already:\n{}",
            published
        );
        assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
        // The work tree holds no uncommitted `.sdh/` residue either.
        assert_eq!(
            g(
                &fx.main_dir,
                &[
                    "status",
                    "--porcelain",
                    "--",
                    ".sdh/project.json",
                    ".sdh/requests"
                ]
            ),
            ""
        );
        // …and the helper's next sync still completes the join, unchanged.
        fx.sync_helper();
        fx.catch_up_main();
        assert_eq!(fx.helper_status(), None, "{:?}", fx.helper_status());
    }

    /// T-000254: a dev branch behind `origin/<dev>` is fast-forwarded before
    /// the approval commits on top — the exact live case (the owner's dev was
    /// three sync commits behind and a naive push would have been refused).
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_approval_fast_forwards_a_dev_behind_origin() {
        let fx = two_installs();
        fx.enable_main();
        fx.sync_helper();
        fx.sync_main();
        // A foreign commit lands on origin/dev that the owner's install lacks —
        // plumbed straight onto the remote (checking dev out in the helper
        // clone would trip over its untracked .sdh files).
        foreign_commit_on(&fx.main_dir, "refs/heads/foreign-tip", "origin/dev");
        g(&fx.main_dir, &["push", "-q", "origin", "foreign-tip:dev"]);
        g(&fx.main_dir, &["branch", "-q", "-D", "foreign-tip"]);
        assert!(
            g(&fx.main_dir, &["rev-parse", "dev"]) != fx.remote_rev("dev").unwrap(),
            "main's dev must be behind"
        );

        let res = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
        assert!(res.published, "{:?}", res.note);
        let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
        assert!(published.contains("helper"), "{}", published);
        assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
        // The local tip carried the foreign commit up, then the approval.
        assert_eq!(
            g(&fx.main_dir, &["rev-parse", "dev"]),
            fx.remote_rev("dev").unwrap()
        );
    }

    /// T-000254: a truly diverged dev defers publishing to the next sync —
    /// `published=false` + a `push_failed` status — and the sync's own merge
    /// pass (T-000248) then carries the approval to origin.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_approval_on_a_diverged_dev_defers_to_the_next_sync() {
        let fx = two_installs();
        fx.enable_main();
        fx.sync_helper();
        fx.sync_main();
        // A foreign commit on origin/dev + a local commit on dev = diverged.
        foreign_commit_on(&fx.main_dir, "refs/heads/foreign-tip", "origin/dev");
        g(&fx.main_dir, &["push", "-q", "origin", "foreign-tip:dev"]);
        g(&fx.main_dir, &["branch", "-q", "-D", "foreign-tip"]);
        write(&fx.main_dir, "docs/scratch2.txt", "local\n");
        g(&fx.main_dir, &["add", "docs/scratch2.txt"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "local"]);

        let res = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
        assert!(!res.published, "a diverged dev must not publish");
        assert!(
            res.note.as_deref().is_some_and(|n| n.contains("diverged")),
            "{:?}",
            res.note
        );
        assert_eq!(fx.main_status().as_deref(), Some("push_failed"));
        // The approval itself stands locally; origin still holds the request.
        let local = fs::read_to_string(fx.main_dir.join(".sdh/project.json")).unwrap();
        assert!(local.contains("helper"), "{}", local);
        assert!(fx.remote_file("dev", ".sdh/requests/helper.json").is_some());

        // The next syncs merge the divergence and carry the approval out —
        // the first pass commits the dirty `.sdh/` the approval left, a later
        // one merges and pushes.
        for _ in 0..3 {
            fx.sync_main();
        }
        let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
        assert!(published.contains("helper"), "{}", published);
        assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
    }

    /// T-000254: dev checked out nowhere here — the approval commits by
    /// plumbing (`commit_files_to_branch`, the `disable_shared_mode` path)
    /// and pushes all the same.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_approval_publishes_when_dev_is_checked_out_elsewhere() {
        let fx = two_installs();
        fx.enable_main();
        fx.sync_helper();
        fx.sync_main();
        g(&fx.main_dir, &["checkout", "-q", "-b", "side"]);

        let res = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
        assert!(res.published, "{:?}", res.note);
        let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
        assert!(published.contains("helper"), "{}", published);
        assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
    }

    /// T-000243 review (third pass), ordering (b): `disable_shared_mode`
    /// completes between the phases — the deletion of `.sdh/` is committed
    /// and pushed and the database flipped. The deferred phase-B pass of the
    /// run that captured the repo while sharing was on must NOT re-publish
    /// `.sdh/project.json` (the stale Main pass used to rebuild and commit
    /// the structure right over the deletion) — the revalidation cancels its
    /// whole policy section.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_disable_between_phase_a_and_phase_b_cancels_the_deferred_pass() {
        let fx = two_installs();
        fx.make_participant();

        let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
        // Sharing is switched off between the phases.
        disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(!fx.main_dir.join(".sdh/project.json").exists());
        assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);

        // The deferred phase B of the pass captured while sharing was on.
        let out = shared.finish(&fx.main_db, Some(&gb()));
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(
            !fx.main_dir.join(".sdh/project.json").exists(),
            "phase B must not resurrect the structure after the switch-off"
        );
        assert_eq!(
            fx.remote_file("dev", ".sdh/project.json"),
            None,
            "the deletion must stand on origin/dev"
        );
        assert!(
            !fx.main_db
                .get_shared_state(fx.main_repo)
                .unwrap()
                .shared_mode
        );
        // and the repo settled no status from the cancelled pass
        assert_eq!(fx.main_status(), None);
    }

    /// T-000243 review (fourth pass): two SharedSyncs of the SAME helper
    /// install race. Pass A captures the ON structure in phase A; the owner
    /// then publishes OFF and pass B accepts it whole; A resumes — its
    /// phase-B revalidation must discover the NEWER authoritative structure
    /// instead of committing with the stale ON snapshot, and the render must
    /// resolve the same fresh policy.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_stale_helper_pass_follows_the_newer_authoritative_policy() {
        let fx = two_installs();
        fx.make_participant();
        let git = gb();
        // A spec the helper could publish if its stale ON snapshot were used.
        write(&fx.helper_dir, "docs/superpowers/specs/x.md", "# x\n");
        // Pass A: phase A only — the ON structure is captured.
        let project = fx
            .helper_db
            .list_all_repos()
            .unwrap()
            .into_iter()
            .find_map(|r| r.project_id);
        let shared_a = run_phase_a(&fx.helper_db, Some(&git), project);
        // The owner turns specs OFF and publishes it; pass B accepts it.
        fx.main_db
            .set_repo_share_specs(fx.main_repo, false)
            .unwrap();
        fx.sync_main();
        fx.sync_helper();
        // And THIS sync's render — the one holding the stale ON snapshot —
        // resolves the same fresh policy: a helper's answer is always
        // authoritative discovery, never the phase-A structure.
        let repo = fx.helper_db.get_repository(fx.helper_repo).unwrap();
        let state = shared_a
            .render_state_of(&fx.helper_db, Some(&git), &repo)
            .unwrap();
        assert!(
            !effective_share_specs(&fx.helper_db, &repo, state.as_ref()).unwrap(),
            "the render must resolve the newer OFF, not the phase-A ON"
        );
        // Pass A resumes: phase B must see OFF — no specs commit of its own.
        let out_a = shared_a.finish(&fx.helper_db, Some(&git));
        assert!(out_a.issues.is_empty(), "{:?}", out_a.issues);
        assert_eq!(
            fx.remote_file("helper-dev", "docs/superpowers/specs/x.md"),
            None,
            "the stale ON pass must not publish the helper's spec"
        );
        assert_eq!(fx.remote_file("dev", "docs/superpowers/specs/x.md"), None);
    }

    /// T-000243 review (fourth pass): without a git binary a HELPER's specs
    /// policy cannot be discovered — `render_structure_opt` refuses instead
    /// of letting a possibly stale work-tree copy answer. The owner's own
    /// policy needs no discovery and still resolves.
    #[test]
    fn render_structure_opt_refuses_a_helper_without_git() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.set_setting("github_login", "helper").unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        db.set_shared_role(repo.id, Some("contributor")).unwrap();
        let err = render_structure_opt(&db, None, &repo).unwrap_err();
        assert!(err.contains("git is unavailable"), "{}", err);
        // The owner side answers from its own row — no git needed.
        db.set_shared_role(repo.id, Some("main")).unwrap();
        db.set_shared_mode(repo.id, true).unwrap();
        assert!(render_structure_opt(&db, None, &repo).unwrap().is_none());
    }

    /// T-000243 review (fourth pass): a pass phase A REFUSED never entered
    /// phase B (`role` is `None`), so `finish` used to settle its stale
    /// untrusted status even after a disable that completed between the
    /// phases had already owned the repo's state. The settlement now happens
    /// under the same guard and only while the lifecycle the pass was sealed
    /// under is still current — the disable moved it, so the pass is stale.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_disable_between_the_phases_keeps_the_disabled_status() {
        let fx = two_installs();
        fx.make_participant();
        // The owner's structure turns unusable: phase A refuses the pass.
        write(&fx.main_dir, ".sdh/project.json", "{ not json");
        let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
        // Sharing is switched off between the phases.
        disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(
            !fx.main_db
                .get_shared_state(fx.main_repo)
                .unwrap()
                .shared_mode
        );
        let _out = shared.finish(&fx.main_db, Some(&gb()));
        assert_eq!(
            fx.main_db
                .get_shared_state(fx.main_repo)
                .unwrap()
                .shared_status,
            None,
            "the disabled repo's status belongs to the disable, not the stale pass"
        );
    }

    /// T-000243 review (sixth pass): a FAILED disable followed by a
    /// re-enable is a lifecycle ROUND TRIP — the state fields end where
    /// they started, which a state snapshot cannot see. The generation
    /// can: the pass sealed before the disable must not settle over the
    /// `push_failed` the disable left behind.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_disable_reenable_round_trip_still_makes_the_pass_stale() {
        let fx = two_installs();
        fx.enable_main();
        let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
        // The disable cannot push: it flips the state AND leaves push_failed.
        let hook = block_pushes_to(&fx, "refs/heads/dev");
        let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(!res.pushed, "{:?}", res);
        assert_eq!(fx.main_status().as_deref(), Some("push_failed"));
        // Sharing is switched back on before the stale pass finishes: mode
        // and role return to exactly what the pass was created under.
        enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap();
        fs::remove_file(&hook).unwrap();
        let _out = shared.finish(&fx.main_db, Some(&gb()));
        assert_eq!(
            fx.main_status().as_deref(),
            Some("push_failed"),
            "the round-tripped lifecycle must still count as moved"
        );
    }

    /// T-000243 review (sixth pass): a successful disable retry clears the
    /// `disabling` marker and the status; an OLDER retry pass that failed
    /// before the clear must not settle its obsolete `push_failed` back.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_successful_retry_supersedes_an_older_retry_failure() {
        let fx = two_installs();
        fx.enable_main();
        let hook = block_pushes_to(&fx, "refs/heads/dev");
        let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(!res.pushed, "{:?}", res);
        // Pass A: phase A only — its retry of the pending deletion fails
        // again while the hook still blocks pushes.
        let shared_a = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
        // A second sync's retry succeeds before pass A finishes.
        fs::remove_file(&hook).unwrap();
        fx.sync_main();
        assert_eq!(fx.main_status(), None);
        // Pass A resumes: its PushFailed note is obsolete — the deletion
        // already reached origin and the marker is gone.
        let _out = shared_a.finish(&fx.main_db, Some(&gb()));
        assert_eq!(
            fx.main_status(),
            None,
            "the superseded retry failure must not be restored"
        );
    }

    /// T-000243 review (eleventh pass): the retry's fetch is its last
    /// read-only step — a re-enable landing while it runs must stop the
    /// retry BEFORE the first mutation (no branch refresh, no deletion
    /// commit, no push), not merely before the marker cleanup. The probe
    /// parks the retry in exactly that window.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_reenable_during_the_retry_fetch_stops_it_before_any_mutation() {
        let fx = two_installs();
        fx.enable_main();
        // The disable cannot push: the `.sdh/` deletion stays pending.
        let hook = block_pushes_to(&fx, "refs/heads/dev");
        let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(!res.pushed, "{:?}", res);
        assert!(ss::read_shared_import(&fx.main_db, fx.main_repo)
            .disabling
            .is_some());
        let head_before = g(&fx.main_dir, &["rev-parse", "HEAD"]);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
        install_retry_post_fetch_probe(fx.main_repo, &fx.main_dir, entered_tx, release_rx);

        let out = std::thread::scope(|s| {
            // Phase A reaches the pending-disable retry; inside its
            // post-fetch window it hands the repo id over and waits.
            let sync = s.spawn(|| run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id)));
            let in_window = entered_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("the retry never reached its post-fetch window");
            assert_eq!(in_window, fx.main_repo);
            // The re-enable lands while the retry is between fetch and the
            // guard: it bumps the lifecycle generation and clears the
            // pending-disable marker.
            enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap();
            release_tx.send(1).unwrap();
            sync.join().unwrap()
        });
        fs::remove_file(&hook).unwrap();
        assert!(
            out.passes.is_empty(),
            "the obsolete retry must not even produce a pass, got {:?}",
            out.passes.len()
        );

        // The stale retry mutated NOTHING: no local deletion commit, the
        // structure is still tracked locally and still on origin.
        assert_eq!(
            g(&fx.main_dir, &["rev-parse", "HEAD"]),
            head_before,
            "the obsolete retry must not commit the `.sdh/` deletion"
        );
        assert!(fx.main_dir.join(".sdh/project.json").is_file());
        assert!(fx.remote_file("dev", ".sdh/project.json").is_some());
        // And it settled no status of its own: the repo is shared again.
        assert!(
            fx.main_db
                .get_shared_state(fx.main_repo)
                .unwrap()
                .shared_mode
        );
    }

    /// T-000243 review (twelfth pass): phase A's branch section may
    /// `reset_to_origin` a non-current branch — rolling it back over a
    /// disable's unpushed deletion commit if the disable lands between the
    /// pass's fetch and its ref updates. The section now runs under the
    /// policy guard gated on the pass's generation: a lifecycle that moved
    /// meanwhile makes every mutation obsolete BEFORE the first ref update.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_phase_a_reset_cannot_roll_back_an_in_flight_disable() {
        let fx = two_installs();
        fx.enable_main();
        // A feature branch is checked out: `dev` stays a non-current ref —
        // exactly the branch the phase-A reset path may move.
        g(&fx.main_dir, &["checkout", "-q", "-b", "feature"]);
        // The disable's push is refused, so its `.sdh/` deletion on `dev`
        // stays pending behind the marker.
        let hook = block_pushes_to(&fx, "refs/heads/dev");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
        install_after_fetch_probe(fx.main_repo, &fx.main_dir, entered_tx, release_rx);

        let mut deletion = String::new();
        std::thread::scope(|s| {
            // Phase A runs to `after_fetch` and parks before its guarded
            // branch section. `_release` frees the worker even when an
            // assertion below panics — `thread::scope` would otherwise
            // wait forever on a still-parked worker (T-000243 review,
            // fifteenth pass).
            let _release = ReleaseOnDrop(release_tx);
            let sync = s.spawn(|| run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id)));
            let in_window = entered_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("phase A never reached its branch section");
            assert_eq!(in_window, fx.main_repo);
            // The disable lands inside the window: deletion commit D on
            // `dev`, sharing off, generation bumped, push still blocked.
            let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
            assert!(!res.pushed, "{:?}", res);
            deletion = g(&fx.main_dir, &["rev-parse", "dev"]);
            assert!(ss::read_shared_import(&fx.main_db, fx.main_repo)
                .disabling
                .is_some());
            // A participant's commit C — a child of the pre-disable tip,
            // still carrying `.sdh/` — lands on origin/dev, and the local
            // remote-tracking ref sees it.
            fs::remove_file(&hook).unwrap();
            let p = g(&fx.main_dir, &["rev-parse", "origin/dev"]);
            let tree = g(&fx.main_dir, &["rev-parse", &format!("{}^{{tree}}", p)]);
            let c = g(
                &fx.main_dir,
                &["commit-tree", &tree, "-p", &p, "-m", "participant work"],
            );
            g(
                &fx.main_dir,
                &["push", "-q", "origin", &format!("{}:dev", c)],
            );
            g(&fx.main_dir, &["fetch", "-q", "origin"]);
            drop(_release);
            sync.join().unwrap();
        });

        // The stale pass must not have reset `dev` over the disable's
        // deletion: the branch still points at D, the marker still waits
        // for the retry, and no backup ref was created by a reset.
        assert_eq!(
            g(&fx.main_dir, &["rev-parse", "dev"]),
            deletion,
            "the obsolete pass must not roll dev back over the disable's commit"
        );
        assert!(ss::read_shared_import(&fx.main_db, fx.main_repo)
            .disabling
            .is_some());
        let backup = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", "refs/sdh-backup/dev"])
            .current_dir(&fx.main_dir)
            .output()
            .unwrap();
        assert!(
            !backup.status.success(),
            "reset_to_origin must not have run for the stale pass"
        );
    }

    /// T-000243 review (thirteenth pass): the generation gate covers PHASE
    /// B too — a pass captured before a repath must not commit or push
    /// from the checkout it no longer owns. Before the fix the deferred
    /// half still ran (only the status settlement was suppressed), so the
    /// old checkout's files, refs and remote all stayed untouched is the
    /// assertion that matters.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_repathed_repo_makes_its_phase_a_pass_skip_phase_b() {
        let fx = two_installs();
        fx.enable_main();
        // A spec waits for phase B to carry it to origin.
        write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
        let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
        let dev_before = g(&fx.main_dir, &["rev-parse", "dev"]);
        // The checkout is rebound while the pass waits for phase B.
        rebind_local_path(
            &fx.main_db,
            fx.main_repo,
            Some(fx.helper_dir.to_str().unwrap()),
        )
        .unwrap();
        let _out = shared.finish(&fx.main_db, Some(&gb()));
        assert_eq!(
            g(&fx.main_dir, &["rev-parse", "dev"]),
            dev_before,
            "the stale pass must not commit from the old checkout"
        );
        assert_eq!(
            fx.remote_file("dev", "docs/superpowers/specs/x.md"),
            None,
            "the stale pass must not push from the old checkout"
        );
    }

    /// T-000243 review (fourteenth pass): `after_fetch` released the policy
    /// guard after the branch section and THEN ran `import_incoming` and the
    /// canon adoption — a repath landing in that window let an obsolete pass
    /// import the old checkout's rows and reconcile them into the NEW
    /// binding's `docs/bug-reports.md`. The whole side-effecting tail now
    /// sits inside the same guarded, freshness-gated hold.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_repath_during_after_fetch_stops_the_import_from_the_old_checkout() {
        let fx = two_installs();
        fx.make_participant();
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        fx.sync_main();
        let imp_before = ss::read_shared_import(&fx.main_db, fx.main_repo);
        let helper_bugs_before =
            fs::read_to_string(fx.helper_dir.join("docs/bug-reports.md")).unwrap_or_default();

        // A bug row the pass's checkout holds in HEAD but the import has not
        // seen yet — exactly what `import_incoming` would pick up.
        write(
            &fx.main_dir,
            "docs/bug-reports.md",
            &bugs_md(&[note(
                "B-500001",
                "committed in the stale checkout",
                "created",
                0,
            )]),
        );
        g(&fx.main_dir, &["add", "docs/bug-reports.md"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "bug row"]);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
        install_after_fetch_probe(fx.main_repo, &fx.main_dir, entered_tx, release_rx);
        let project = fx
            .main_db
            .list_all_repos()
            .unwrap()
            .into_iter()
            .find_map(|r| r.project_id);
        std::thread::scope(|s| {
            let _release = ReleaseOnDrop(release_tx);
            let sync = s.spawn(|| run_phase_a(&fx.main_db, Some(&gb()), project));
            let in_window = entered_rx
                .recv_timeout(Duration::from_secs(60))
                .expect("phase A never reached after_fetch");
            assert_eq!(in_window, fx.main_repo);
            // The checkout is rebound while the pass waits before its
            // guarded section: the generation moves under both spellings.
            rebind_local_path(
                &fx.main_db,
                fx.main_repo,
                Some(fx.helper_dir.to_str().unwrap()),
            )
            .unwrap();
            drop(_release);
            sync.join().unwrap();
        });

        // The stale pass imported NOTHING: no row in the database, no blob
        // bookkeeping, and the new binding's bug file was not regenerated
        // with the old checkout's rows.
        assert!(
            fx.main_db
                .get_bug_by_display_id(fx.main_repo, "B-500001")
                .unwrap()
                .is_none(),
            "the obsolete pass must not import the old checkout's bug row"
        );
        let imp_after = ss::read_shared_import(&fx.main_db, fx.main_repo);
        assert_eq!(
            imp_after.blobs.get("docs/bug-reports.md"),
            imp_before.blobs.get("docs/bug-reports.md"),
            "the import bookkeeping must not move for a stale pass"
        );
        assert_eq!(
            fs::read_to_string(fx.helper_dir.join("docs/bug-reports.md")).unwrap_or_default(),
            helper_bugs_before,
            "reconcile must not write the old checkout's rows into the new binding"
        );
    }

    /// T-000243 review (sixth pass): `accept_new_main_branch` resolves the
    /// status between phase A and `finish` — the generation bump makes the
    /// older refused pass stale, so it cannot restore the rejection the
    /// user just accepted.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_accepted_main_branch_is_not_restored_by_a_stale_pass() {
        let fx = two_installs();
        fx.make_participant();
        // The owner moves the dev branch: the helper's pin now refuses it.
        let structure = fs::read_to_string(fx.main_dir.join(".sdh/project.json")).unwrap();
        let moved = structure.replace("\"dev_branch\": \"dev\"", "\"dev_branch\": \"next\"");
        assert_ne!(moved, structure, "the fixture structure must carry the pin");
        write(&fx.main_dir, ".sdh/project.json", &moved);
        g(&fx.main_dir, &["add", ".sdh"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "move dev branch"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        // The first sync settles the untrusted status; a second phase A
        // captures the same refusal in a fresh pass.
        fx.sync_helper();
        assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));
        let project = fx
            .helper_db
            .list_all_repos()
            .unwrap()
            .into_iter()
            .find_map(|r| r.project_id);
        let shared = run_phase_a(&fx.helper_db, Some(&gb()), project);
        // The user accepts the new branch: pin and status are cleared.
        accept_new_main_branch(&fx.helper_db, fx.helper_repo).unwrap();
        assert_eq!(fx.helper_status(), None);
        // The stale pass must not settle the refusal back.
        let _out = shared.finish(&fx.helper_db, Some(&gb()));
        assert_eq!(
            fx.helper_status(),
            None,
            "the accepted branch must not be refused again by a stale pass"
        );
    }

    /// T-000243 review (seventh pass): an obsolete disable retry must not
    /// clear a NEWER pending-disable marker. `clear_disabling` verifies the
    /// lifecycle generation it was started under — a re-enable plus a fresh
    /// disable bumped it meanwhile, so the old retry's cleanup is refused.
    #[test]
    fn an_obsolete_retry_cannot_clear_a_newer_disable_marker() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let mut imp = ss::SharedImport::default();
        imp.disabling = Some("dev".into());
        ss::write_shared_import(&db, repo.id, &imp).unwrap();
        // The retry pass starts under the current generation…
        let gen0 = lifecycle_generation(repo.id, root);
        // …then a newer lifecycle lands: re-enable + a fresh disable.
        bump_lifecycle_generation(repo.id, root);
        bump_lifecycle_generation(repo.id, root);
        assert_eq!(
            clear_disabling(&db, repo.id, root, gen0).unwrap(),
            false,
            "the obsolete retry must leave the newer marker alone"
        );
        assert_eq!(
            ss::read_shared_import(&db, repo.id).disabling.as_deref(),
            Some("dev")
        );
        // The retry of the CURRENT operation may clear it.
        let now = lifecycle_generation(repo.id, root);
        assert_eq!(clear_disabling(&db, repo.id, root, now).unwrap(), true);
        assert!(ss::read_shared_import(&db, repo.id).disabling.is_none());
    }

    /// T-000243 review (seventh pass): the generation key carries the local
    /// path — rebinding the repo must stale passes keyed by the old
    /// spelling, on both sides of the change. Eighth pass: the rebind is
    /// one guarded operation, so the invalidation cannot be split from
    /// the binding write.
    #[test]
    fn a_repathed_repo_invalidates_passes_keyed_by_the_old_path() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        db.set_repo_local_path(repo.id, Some("/old/root")).unwrap();
        let old = Path::new("/old/root");
        let new = Path::new("/new/root");
        let g_old = lifecycle_generation(repo.id, old);
        let g_new = lifecycle_generation(repo.id, new);
        rebind_local_path(&db, repo.id, Some("/new/root")).unwrap();
        assert_ne!(
            lifecycle_generation(repo.id, old),
            g_old,
            "a pass captured under the old path must go stale"
        );
        assert_ne!(lifecycle_generation(repo.id, new), g_new);
        // Ninth pass: a spelling that differs only by a trailing separator
        // compares EQUAL under `Path` but is a DIFFERENT literal generation
        // key — both spellings must be bumped, never normalized away.
        let g_trailing = lifecycle_generation(repo.id, Path::new("/new/root/"));
        rebind_local_path(&db, repo.id, Some("/new/root/")).unwrap();
        assert_ne!(
            lifecycle_generation(repo.id, Path::new("/new/root/")),
            g_trailing,
            "the new spelling's own key must be bumped too"
        );
    }

    /// T-000243 review (eighth pass): an OBSOLETE phase-A cleanup — one
    /// whose `NotFound` observation predates a newer accepted structure —
    /// must not erase the role the newer lifecycle established. The
    /// freshness gate compares the cleanup's expected generation with the
    /// current one under the guard.
    #[test]
    fn an_obsolete_cleanup_cannot_erase_a_newer_role() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        db.set_shared_role(repo.id, Some("contributor")).unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        // Sync A observed `NotFound` under generation g0 and paused…
        let g0 = lifecycle_generation(repo.id, root);
        // …then the owner republished and sync B accepted: a NEW lifecycle.
        db.set_shared_role(repo.id, Some("pending")).unwrap();
        bump_lifecycle_generation(repo.id, root);
        // A resumes: its cleanup is obsolete — the gate refuses the write.
        assert_eq!(foreign_state_cleanup(&db, repo.id, root, g0), 0);
        assert_eq!(
            db.get_shared_state(repo.id).unwrap().shared_role.as_deref(),
            Some("pending"),
            "the newer accepted role must survive the obsolete cleanup"
        );
        // The same cleanup under the CURRENT generation does clear — and
        // reports its bump count so a same-pass pin cleanup stays gated
        // on the RESULT (ninth pass).
        let now = lifecycle_generation(repo.id, root);
        assert_eq!(foreign_state_cleanup(&db, repo.id, root, now), 1);
        assert_eq!(db.get_shared_state(repo.id).unwrap().shared_role, None);
        assert_eq!(
            lifecycle_generation(repo.id, root),
            now + 1,
            "the reported bump count matches the generation move"
        );
    }

    /// T-000243 review (eighth pass): the pass's own transition is gated
    /// the same way — a stale `expected` skips the write entirely.
    #[test]
    fn a_stale_expected_generation_skips_the_passs_own_transition() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let g0 = lifecycle_generation(repo.id, root);
        let mut pass = new_pass(&repo, root, "me");
        // A foreign lifecycle lands before the pass's own write.
        bump_lifecycle_generation(repo.id, root);
        pass_role_transition(&mut pass, &db, Some("contributor"), g0);
        assert_eq!(
            db.get_shared_state(repo.id).unwrap().shared_role,
            None,
            "the obsolete transition must not write"
        );
        assert_eq!(pass.own_bumps, 0, "and must not count a bump it skipped");
    }

    /// T-000243 review (seventh pass): a newer phase-A `NotFound` cleanup
    /// (belongs to no pass) clears the cached role — an OLDER pass refused
    /// as untrusted must not settle `shared_untrusted` back over it.
    #[test]
    fn a_newer_not_found_cleanup_stales_an_older_refused_pass() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        db.set_shared_role(repo.id, Some("contributor")).unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let mut pass = new_pass(&repo, root, "me");
        pass.note_untrusted("structure refused".into());
        let g0 = lifecycle_generation(repo.id, root);
        pass.seal_lifecycle_gen(g0);
        // The newer sync's phase A finds no structure at all: the cleanup
        // is a lifecycle transition even though it produces no pass. Its
        // own generation is still current, so the gate lets it through.
        foreign_state_cleanup(&db, repo.id, root, g0);
        let mut sync = SharedSync::empty();
        sync.passes.push(pass);
        let _out = sync.finish(&db, None);
        assert_eq!(
            db.get_shared_state(repo.id).unwrap().shared_status,
            None,
            "the stale refusal must not be restored over the cleanup"
        );
    }

    /// T-000243 review (seventh pass): the counterpart — a pass's OWN
    /// lifecycle transition (role adoption) bumps the generation too, but
    /// `seal_lifecycle_gen` forgives exactly its own bumps, so the pass
    /// still settles its status.
    #[test]
    fn a_passs_own_role_adoption_does_not_stale_it() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let g0 = lifecycle_generation(repo.id, root);
        let mut pass = new_pass(&repo, root, "me");
        pass_role_transition(&mut pass, &db, Some("contributor"), g0);
        pass.note(SharedStatus::NoOwnBranch, "");
        pass.seal_lifecycle_gen(g0);
        let mut sync = SharedSync::empty();
        sync.passes.push(pass);
        let _out = sync.finish(&db, None);
        assert_eq!(
            db.get_shared_state(repo.id)
                .unwrap()
                .shared_status
                .as_deref(),
            Some("no_own_branch"),
            "the pass's own transition must not stale it"
        );
    }

    /// T-000243 review (eighteenth pass): the auto-commit branch IS the
    /// pass's own branch — changing or clearing it mid-pass must bump the
    /// lifecycle generation, or phase B keeps committing and pushing to
    /// the branch set the pass captured.
    #[test]
    fn changing_the_autocommit_branch_bumps_the_lifecycle_generation() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        db.set_repo_local_path(repo.id, Some(dir.path().to_str().unwrap()))
            .unwrap();
        let stored = db.get_repository(repo.id).unwrap().local_path.unwrap();
        let root = Path::new(&stored);
        let g0 = lifecycle_generation(repo.id, root);
        set_autocommit_branch_guarded(&db, repo.id, Some("dev")).unwrap();
        assert!(
            lifecycle_generation(repo.id, root) > g0,
            "setting the branch must stale in-flight passes"
        );
        let g1 = lifecycle_generation(repo.id, root);
        set_autocommit_branch_guarded(&db, repo.id, Some("dev")).unwrap();
        assert_eq!(
            lifecycle_generation(repo.id, root),
            g1,
            "a no-op set must not stale passes"
        );
        set_autocommit_branch_guarded(&db, repo.id, None).unwrap();
        assert!(
            lifecycle_generation(repo.id, root) > g1,
            "clearing the branch must stale in-flight passes"
        );
    }

    /// T-000243 review (second pass): every writer of the policy-bearing
    /// structure waits for the per-repo guard — `enable_shared_mode`,
    /// `approve_join_request` and `disable_shared_mode` (it commits the
    /// deletion of `.sdh/`) are not answered while a policy section holds it.
    /// The end-to-end interleaving with phase B and the OFF setter is
    /// `an_approval_and_a_specs_toggle_never_publish_a_stale_on_structure`.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn structure_writers_wait_for_the_policy_guard() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.set_setting("github_login", "Owner").unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository_by_name("Owner/api").unwrap();
        // A bare folder with a `.git` entry passes `repo_root`; every writer
        // then reaches the guard without spawning git (they fail fast on the
        // missing project / dev branch / checkout only after the release).
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        db.set_repo_local_path(repo.id, Some(dir.path().to_str().unwrap()))
            .unwrap();
        db.set_shared_mode(repo.id, true).unwrap();
        db.set_shared_role(repo.id, Some("main")).unwrap();

        let guard = specs_policy_guard(repo.id);
        let (en_tx, en_rx) = std::sync::mpsc::channel();
        let (ap_tx, ap_rx) = std::sync::mpsc::channel();
        let (di_tx, di_rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let held = guard.lock().unwrap();
            s.spawn(|| {
                let _ = en_tx.send(enable_shared_mode(&db, &gb(), repo.id, false));
            });
            s.spawn(|| {
                let _ = ap_tx.send(approve_join_request(&db, Some(&gb()), repo.id, "someone"));
            });
            s.spawn(|| {
                let _ = di_tx.send(disable_shared_mode(&db, &gb(), repo.id));
            });
            assert!(
                en_rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "enable must wait for the policy guard"
            );
            assert!(
                ap_rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "the approval must wait for the policy guard"
            );
            assert!(
                di_rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "disable must wait for the policy guard"
            );
            // Release before the scope joins the writers.
            drop(held);
        });
    }

    /// T-000243 review (already-shared repos): a user rule that keeps the
    /// folder ignored while the effective policy is ON must not silently kill
    /// the transport — the recurring pass diagnoses it (once per change) and
    /// never removes the rule by itself.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_user_rule_ignoring_specs_is_diagnosed_while_the_policy_is_on() {
        let fx = two_installs();
        fx.make_participant();
        // This repo's own case: a user rule that hides the folder without
        // naming it, kept by the owner on purpose (never auto-removed).
        write(&fx.main_dir, ".gitignore", "superpowers/\n");
        write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");

        // Enabled with OFF: the folder is not a shared path, its rules are the
        // user's own business — no diagnostic, no note, nothing travels.
        assert!(set_repo_share_specs(&fx.main_db, fx.main_repo, false)
            .unwrap()
            .is_none());
        let out = fx.sync_main();
        assert!(
            !out.issues
                .iter()
                .any(|i| i.target.as_deref() == Some(".gitignore")),
            "{:?}",
            out.issues
        );
        assert_eq!(fx.remote_file("dev", "docs/superpowers/specs/x.md"), None);

        // Flipped ON later, after the repo is already shared: the setter says
        // right away that user rules still hide the folder ...
        let note = set_repo_share_specs(&fx.main_db, fx.main_repo, true)
            .unwrap()
            .expect("the ON transition of an already-shared repo must warn");
        assert!(note.contains("superpowers/"), "{}", note);
        // ... and the recurring pass diagnoses it instead of silently sending
        // nothing.
        let out = fx.sync_main();
        let diag = out
            .issues
            .iter()
            .find(|i| {
                i.code == Code::ManagedFileFailed && i.target.as_deref() == Some(".gitignore")
            })
            .expect("the silently blocked specs must be diagnosed");
        assert!(
            diag.detail
                .as_deref()
                .unwrap_or_default()
                .contains("superpowers/"),
            "{:?}",
            diag
        );
        // The rule survived: removal stays behind the preflight confirmation.
        assert_eq!(
            fs::read_to_string(fx.main_dir.join(".gitignore")).unwrap(),
            "superpowers/\n"
        );
        // And nothing was silently committed: the folder is ignored, so no
        // specs pathspec had anything to send.
        assert_eq!(fx.remote_file("dev", "docs/superpowers/specs/x.md"), None);
        assert_eq!(
            g(&fx.main_dir, &["ls-files", "--", "docs/superpowers/"]),
            ""
        );

        // Opting out stops the diagnosis: the folder is the user's own
        // business again, no issue, no noise.
        set_repo_share_specs(&fx.main_db, fx.main_repo, false).unwrap();
        let out = fx.sync_main();
        assert!(
            !out.issues
                .iter()
                .any(|i| i.target.as_deref() == Some(".gitignore")),
            "{:?}",
            out.issues
        );
    }

    fn sample_structure() -> ProjectStructure {
        ProjectStructure {
            format: 1,
            project: ss::StructProject {
                name: "Acme".into(),
                project_type: "standard".into(),
            },
            main: ss::StructMain {
                login: "Owner".into(),
                dev_branch: "dev".into(),
            },
            repos: vec![ss::StructRepo {
                github: "Owner/api".into(),
                role: "server".into(),
                share_specs: None,
            }],
            microservices: vec![],
            topology: None,
            participants: vec![],
        }
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn chronology_v2_repairs_seed_and_rejects_a_late_legacy_writer() {
        use crate::sync::edit_clocks::{
            ledger_path, render_protocol, value_hash, ClockEntry, ClockLedger, FILE_KEY,
        };

        let fx = two_installs();
        let git = gb();
        let root = &fx.main_dir;
        let path = "docs/todo-notes.md";
        let clock = ledger_path(path);
        let old = b"obsolete note\n";
        let edit_date = "--date=2025-01-01T00:00:00Z";
        let activation_date = "2025-01-02T00:00:00Z";
        let edit_time = 1_735_689_600;
        let seed_time = edit_time + 86_400;
        let mut structure = sample_structure();
        structure.participants.push(ss::Participant {
            login: "helper".into(),
            branch: "helper-dev".into(),
            band_start: 500_000,
        });
        write(
            root,
            STRUCTURE_REL_PATH,
            &serde_json::to_string(&structure).unwrap(),
        );
        write(
            root,
            &app_version_rel_path("owner"),
            r#"{"app_version":"1.25.2"}"#,
        );
        write(
            root,
            &app_version_rel_path("helper"),
            r#"{"app_version":"1.25.2"}"#,
        );
        write(root, path, std::str::from_utf8(old).unwrap());
        g(
            root,
            &["add", "-f", STRUCTURE_REL_PATH, ".sdh/app-versions", path],
        );
        g(
            root,
            &[
                "commit",
                "-qm",
                "accept shared data",
                "--date=2024-12-31T00:00:00Z",
            ],
        );
        g(root, &["rm", "-q", path]);
        g(root, &["commit", "-qm", "remove obsolete note", edit_date]);
        let commit =
            |parent: &str, subject: &str, login: &str, changes: &[(&str, Option<&[u8]>)]| {
                let changes: Vec<_> = changes
                    .iter()
                    .map(|(path, bytes)| FileChange {
                        rel_path: (*path).into(),
                        content: bytes.map(|b| {
                            edit_history::committed_bytes(&git, root, b.to_vec(), "100644").unwrap()
                        }),
                    })
                    .collect();
                git_sync::commit_files_onto_rev(
                    &git,
                    root,
                    parent,
                    &changes,
                    &format!("{subject}\n\nSDH-Participant: {login}"),
                    SDH_COMMIT_NAME,
                    SDH_COMMIT_EMAIL,
                )
                .unwrap()
                .unwrap()
            };
        let service = "chore(sdh-sync): sync shared files";
        let push = |tip: &str, branch: &str| {
            g(
                root,
                &[
                    "push",
                    "-q",
                    "origin",
                    &format!("{tip}:refs/heads/{branch}"),
                ],
            );
        };
        let baseline = commit(
            &g(root, &["rev-parse", "HEAD"]),
            service,
            "owner",
            &[(path, Some(old))],
        );
        let mut ledger = ClockLedger::new(path);
        ledger.stamp(
            FILE_KEY,
            ClockEntry {
                h: value_hash(old),
                t: seed_time,
                src: stamp_src_marker(&baseline, "activation"),
                del: false,
            },
        );
        let activation = commit(
            &baseline,
            ACTIVATION_SUBJECT,
            "owner",
            &[
                (&clock, Some(ledger.serialize().unwrap().as_bytes())),
                (
                    PROTOCOL_PATH,
                    Some(render_protocol(activation_date, &baseline).as_bytes()),
                ),
            ],
        );
        let helper_version = app_version_rel_path("helper");
        let helper_old = commit(
            &activation,
            service,
            "helper",
            &[(&helper_version, Some(br#"{"app_version":"1.25.0"}"#))],
        );
        push(&activation, "dev");
        push(&helper_old, "helper-dev");
        let fetch = || git_sync::fetch_shared_heads(&git, root).unwrap();
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        let mut pass = new_pass(&repo, root, "owner");
        pass.role = Some(Role::Main);
        pass.structure = Some(structure);
        pass.own_branch = Some("dev".into());
        pass.recipients = vec!["dev".into(), "helper-dev".into()];
        pass.fetched = true;
        let repair = |pass: &mut RepoPass| repair_published_history(&fx.main_db, &git, pass);
        fetch();
        let hold = repair(&mut pass).unwrap_err();
        assert!(
            hold.contains(path) && hold.contains("helper-dev") && hold.contains("1.25.0"),
            "{hold}"
        );
        assert_eq!(fx.remote_rev("dev").unwrap(), activation);
        assert_eq!(fx.remote_rev("helper-dev").unwrap(), helper_old);

        let mut helper_pass = new_pass(&repo, root, "helper");
        helper_pass.role = Some(Role::Contributor);
        helper_pass.structure = pass.structure.clone();
        helper_pass.recipients = vec!["helper-dev".into(), "dev".into()];
        helper_pass.fetched = true;
        publish_held_writer_version(
            &fx.helper_db,
            &git,
            &mut helper_pass,
            r#"{"app_version":"1.25.2"}"#,
        )
        .unwrap();
        let updated = fx.remote_rev("helper-dev").unwrap();
        assert_ne!(updated, helper_old);
        assert_eq!(
            g(root, &["diff", "--name-only", &helper_old, &updated]),
            helper_version
        );
        assert_eq!(fx.remote_rev("dev").unwrap(), activation);
        fetch();
        assert!(repair(&mut pass).unwrap());
        let dev_repaired = fx.remote_rev("dev").unwrap();
        let helper_repaired = fx.remote_rev("helper-dev").unwrap();
        let check_deleted = |branch| {
            assert!(fx.remote_file(branch, path).is_none());
            let marker = fx.remote_file(branch, PROTOCOL_PATH).unwrap();
            let protocol = crate::sync::edit_clocks::parse_protocol(marker.as_bytes()).unwrap();
            assert_eq!(protocol.chronology, RECOVERED_CHRONOLOGY_VERSION);
            assert_eq!(protocol.activated_at, activation_date);
            assert_eq!(protocol.baseline_commit, baseline);
            let ledger =
                ClockLedger::parse_at(fx.remote_file(branch, &clock).unwrap().as_bytes(), &clock)
                    .unwrap();
            let tombstone = ledger.get(FILE_KEY).unwrap();
            assert!(tombstone.del);
            assert_eq!(tombstone.t, edit_time);
        };
        check_deleted("dev");
        check_deleted("helper-dev");
        fetch();
        assert!(!repair(&mut pass).unwrap());
        assert_eq!(fx.remote_rev("dev").unwrap(), dev_repaired);

        ledger.stamp(
            FILE_KEY,
            ClockEntry {
                h: value_hash(old),
                t: seed_time + 1,
                src: stamp_src_marker(&helper_repaired, path),
                del: false,
            },
        );
        let late = commit(
            &helper_repaired,
            service,
            "helper",
            &[
                (path, Some(old)),
                (&clock, Some(ledger.serialize().unwrap().as_bytes())),
            ],
        );
        push(&late, "helper-dev");
        fetch();
        assert!(repair(&mut pass).unwrap());
        check_deleted("dev");
        check_deleted("helper-dev");
        fetch();
        assert!(!repair(&mut pass).unwrap());

        let helper = &fx.helper_dir;
        g(helper, &["pull", "-q", "--ff-only", "origin", "helper-dev"]);
        git_sync::fetch_shared_heads(&git, helper).unwrap();
        assert!(!helper.join(path).exists());
        let incoming = g(helper, &["rev-parse", "HEAD"]);
        let tree = g(helper, &["rev-parse", "HEAD^{tree}"]);
        let service_identity = [
            format!("user.name={SDH_COMMIT_NAME}"),
            format!("user.email={SDH_COMMIT_EMAIL}"),
        ];
        let parked = g(
            helper,
            &[
                "-c",
                &service_identity[0],
                "-c",
                &service_identity[1],
                "commit-tree",
                &tree,
                "-p",
                &helper_repaired,
                "-m",
                service,
                "-m",
                "SDH-Participant: helper",
            ],
        );
        let adopt = |tree: &str, local: &str, incoming: &str| {
            let join = g(
                helper,
                &[
                    "-c",
                    &service_identity[0],
                    "-c",
                    &service_identity[1],
                    "commit-tree",
                    tree,
                    "-p",
                    local,
                    "-p",
                    incoming,
                    "-m",
                    TRANSPORT_MERGE_SUBJECT,
                    "-m",
                    "SDH-Participant: helper",
                ],
            );
            g(helper, &["merge", "-q", "--ff-only", &join]);
            join
        };
        adopt(&tree, &parked, &incoming);
        git_sync::config_set(&git, helper, DRIVER_AUTHORITY_KEY, "owner dev").unwrap();
        let dev = fx.remote_rev("dev").unwrap();
        let marker = recovered_marker(&git, root, &dev).unwrap().unwrap();
        let other = "docs/backend-requirements/REQ-012.md";
        let scope = [
            path.into(),
            other.into(),
            crate::sync::edit_clocks::CLOCKS_DIR.into(),
        ];
        let primary = |file: &str, text: &str| {
            write(helper, file, text);
            let mut diagnostics = Vec::new();
            let held = stamp_worktree_with_layout(
                &git,
                helper,
                &scope,
                true,
                Some(&marker),
                BTreeSet::new(),
                &super::super::local_req_closure::DeletionFences::default(),
                &mut diagnostics,
            )
            .unwrap();
            assert!(
                held.is_empty() && diagnostics.is_empty(),
                "{held:?}: {diagnostics:?}"
            );
            let clock = ledger_path(file);
            let stamp = ClockLedger::parse_at(&fs::read(helper.join(&clock)).unwrap(), &clock)
                .unwrap()
                .get(FILE_KEY)
                .unwrap()
                .clone();
            assert!(stamp.src.starts_with("w2:"));
            g(helper, &["add", "-f", file, &clock]);
            g(
                helper,
                &[
                    "-c",
                    &service_identity[0],
                    "-c",
                    &service_identity[1],
                    "commit",
                    "-qm",
                    service,
                    "-m",
                    "SDH-Participant: helper",
                ],
            );
            stamp
        };
        // Two actual stamping passes, with publication held until both exist.
        let edits = [
            (path, "a genuinely new note"),
            (other, "an independent new requirement"),
        ];
        let stamps = edits.map(|(file, text)| primary(file, &format!("{text}\n")));
        let local = g(helper, &["rev-parse", "HEAD"]);
        let plan = |stage: &str, source: &str, target: &str| {
            let LocalCommits::IncludesParkedJoin(parked) =
                classify_local_commits(&git, helper, source, Some(target), true, false, true)
                    .unwrap()
            else {
                panic!("missing checked parked ancestor below {source}");
            };
            assert_eq!(parked.primaries.len(), edits.len());
            shared_commit_on_tip_with_layout(
                &git,
                helper,
                source,
                target,
                "helper",
                &scope,
                &[],
                &None,
                true,
                &mut vec![],
                Some((&parked, pass.structure.as_ref().unwrap())),
                false,
            )
            .unwrap_or_else(|error| panic!("{stage}: {error}"))
        };
        assert_eq!(
            fx.remote_rev("helper-dev").as_deref(),
            Some(incoming.as_str())
        );
        let next_incoming = commit(
            &incoming,
            service,
            "helper",
            &[(&helper_version, Some(br#"{"app_version":"1.25.3"}"#))],
        );
        push(&next_incoming, "helper-dev");
        git_sync::fetch_shared_heads(&git, helper).unwrap();
        g(
            helper,
            &[
                "-c",
                &service_identity[0],
                "-c",
                &service_identity[1],
                "merge",
                "--no-ff",
                "-qm",
                &format!("{TRANSPORT_MERGE_SUBJECT}\n\nSDH-Participant: helper"),
                &next_incoming,
            ],
        );
        let post_merge = g(helper, &["rev-parse", "HEAD"]);
        assert_eq!(g(helper, &["rev-parse", "HEAD^"]), local);
        let detached = plan("first delivery", &post_merge, &next_incoming).unwrap();
        assert_eq!(
            g(helper, &["rev-parse", &format!("{detached}^")]),
            next_incoming
        );
        for ((file, _), original) in edits.into_iter().zip(stamps) {
            let published = committed_ledger(&git, helper, &detached, file, true)
                .unwrap()
                .unwrap();
            let bound = published.get(FILE_KEY).unwrap();
            assert_eq!(
                (bound.t, &bound.h, bound.del),
                (original.t, &original.h, original.del)
            );
            assert_ne!(bound.src, original.src);
        }
        g(
            helper,
            &[
                "push",
                "-q",
                "origin",
                &format!("{detached}:refs/heads/helper-dev"),
            ],
        );
        assert_eq!(g(helper, &["rev-parse", "HEAD"]), post_merge);
        assert!(!Command::new("git")
            .args(["cat-file", "-e", &parked])
            .current_dir(&fx.origin)
            .status()
            .unwrap()
            .success());
        git_sync::fetch_shared_heads(&git, helper).unwrap();
        assert_eq!(plan("retry before adoption", &post_merge, &detached), None);
        // A fully tree-identical join can retain both changed documents and
        // journals once the incoming tree independently proves both edits.
        // It must not drop the original introduction records, or publish
        // their ancestry on a later pass.
        let tree = g(helper, &["rev-parse", &format!("{detached}^{{tree}}")]);
        let adopted = adopt(&tree, &post_merge, &detached);
        assert_eq!(
            plan("retry after tree-identical adoption", &adopted, &detached),
            None
        );
        fetch();
        assert!(repair(&mut pass).unwrap());
        for (file, text) in edits {
            assert_eq!(fx.remote_file("dev", file).unwrap().trim(), text);
            assert_eq!(fx.remote_file("helper-dev", file).unwrap().trim(), text);
        }
        fetch();
        assert!(!repair(&mut pass).unwrap());
    }

    #[test]
    fn status_note_ui_detail_is_coded_where_the_ui_needs_a_code() {
        let note = |detail: &str, ui: Option<&str>| StatusNote {
            status: SharedStatus::Untrusted,
            detail: detail.to_string(),
            diverged: None,
            rejected_branch: None,
            ui: ui.map(String::from),
        };
        // A changed dev branch: the UI gets the code, the issue keeps the text.
        let coded = ss::dev_branch_changed_reason("dev", "next");
        let n = note(&ss::humanize_untrusted_reason(&coded), Some(&coded));
        assert_eq!(n.ui_detail().as_deref(), Some(coded.as_str()));
        assert_eq!(n.detail, "dev branch changed from dev to next");
        // Any other reason is shown as text.
        assert_eq!(
            note("main is not the repo owner", None)
                .ui_detail()
                .as_deref(),
            Some("main is not the repo owner")
        );
        assert_eq!(note("  ", None).ui_detail(), None);
    }

    #[test]
    fn shared_state_decides_sharedness() {
        let st = |mode, role: Option<&str>| RepoSharedState {
            repo_id: 1,
            shared_mode: mode,
            shared_role: role.map(String::from),
            shared_status: None,
            shared_status_detail: None,
            share_specs: true,
            rule_proposals_mode: "auto".to_string(),
        };
        assert!(!is_shared_state(&st(false, None)));
        assert!(is_shared_state(&st(true, None)));
        assert!(is_shared_state(&st(false, Some("contributor"))));
        assert!(is_shared_state(&st(false, Some("pending"))));
    }

    // ----- pathspec per role ------------------------------------------------

    #[test]
    fn pathspec_per_role() {
        let main = shared_pathspec(Role::Main, "Owner", true);
        assert!(main.iter().any(|p| p == PROTOCOL_PATH));
        assert!(sole_writer(PROTOCOL_PATH));
        for p in [
            "docs/todo.md",
            "docs/done.md",
            "docs/bug-reports.md",
            "docs/InOutBox",
            "docs/server-api",
            "docs/backend-requirements",
            ".gitignore",
            ".gitattributes",
            ".sdh/project.json",
            ".sdh/requests",
            "docs/sdh_skills",
            "docs/superpowers",
            "docs/codex",
        ] {
            assert!(main.iter().any(|x| x == p), "main lacks {}", p);
        }
        assert_eq!(exclude_specs(&main).len(), 2);

        // T-000243: the specs folder leaves the pathspec of BOTH roles when the
        // policy is off; `docs/sdh_skills/` stays main-only either way.
        // T-000247: `docs/codex/` is main-only under the same flag.
        let main_off = shared_pathspec(Role::Main, "Owner", false);
        assert!(!main_off.iter().any(|x| x == "docs/superpowers"));
        assert!(!main_off.iter().any(|x| x == "docs/codex"));
        assert!(main_off.iter().any(|x| x == "docs/sdh_skills"));

        let contributor = shared_pathspec(Role::Contributor, "helper", true);
        assert!(contributor.iter().any(|x| x == "docs/todo.md"));
        assert!(contributor.iter().any(|x| x == "docs/superpowers"));
        // T-000190: the only `.sdh` paths of a non-main role are its own
        // version file and the edit-clock ledgers (T-000265 — every
        // publishing role carries them, they merge by CRDT union) — never
        // the owner-only structure or requests dir.
        assert!(contributor.iter().all(|x| !x.starts_with(".sdh")
            || x == ".sdh/app-versions/helper.json"
            || x == crate::sync::edit_clocks::CLOCKS_DIR));
        assert!(!contributor.iter().any(|x| x == "docs/sdh_skills"));
        // T-000247: a helper never publishes the codex mirror — it arrives
        // through merge/ff, not through the helper's commits.
        assert!(!contributor.iter().any(|x| x == "docs/codex"));
        assert!(exclude_specs(&contributor).is_empty());

        let contributor_off = shared_pathspec(Role::Contributor, "helper", false);
        assert!(!contributor_off.iter().any(|x| x == "docs/superpowers"));
        assert!(!contributor_off.iter().any(|x| x == "docs/codex"));

        // A pending helper sends only its request and its own version file —
        // specs never travel for it, whatever the flag says.
        for flag in [true, false] {
            assert_eq!(
                shared_pathspec(Role::Pending, "helper", flag),
                vec![
                    ".sdh/requests/helper.json".to_string(),
                    ".sdh/app-versions/helper.json".to_string(),
                ]
            );
        }

        // An empty or unsafe login must not produce `.sdh/app-versions/.json`:
        // the path is skipped, never guessed (preflight callers pass "").
        assert!(shared_pathspec(Role::Main, "", true)
            .iter()
            .all(|x| !x.starts_with(APP_VERSIONS_REL_DIR)));
        assert_eq!(
            shared_pathspec(Role::Pending, "", true),
            vec![".sdh/requests/.json".to_string()]
        );
    }

    // ----- app versions (T-000190) ------------------------------------------

    #[test]
    fn own_app_version_writes_once() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_own_app_version(tmp.path(), "Helper").unwrap();
        let path = tmp.path().join(".sdh/app-versions/helper.json");
        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            body,
            format!("{{\"app_version\":\"{}\"}}\n", env!("CARGO_PKG_VERSION"))
        );
        // Same bytes — no rewrite (the mtime must not move).
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        write_own_app_version(tmp.path(), "Helper").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn app_version_parse_is_never_guessed() {
        assert_eq!(parse_app_version("{}"), None);
        assert_eq!(parse_app_version("not json"), None);
        assert_eq!(parse_app_version("{\"app_version\":1}"), None);
        assert_eq!(
            parse_app_version("{\"app_version\":\"1.23.0\"}").as_deref(),
            Some("1.23.0")
        );
    }

    /// T-000190: both installs publish `.sdh/app-versions/<login>.json` on the
    /// dev branch, and the owner's activity listing reports them.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn app_versions_reach_dev_and_the_activity() {
        let fx = two_installs();
        fx.make_participant_via_syncs();
        // The owner's next pass merges the helper branch into dev — the
        // contributor's version file lands there with the rest of its share.
        fx.sync_main();
        for login in ["owner", "helper"] {
            let full = format!("{}/{}.json", APP_VERSIONS_REL_DIR, login);
            let body = fx
                .remote_file("dev", &full)
                .unwrap_or_else(|| panic!("{} missing on dev", full));
            assert_eq!(
                body,
                format!("{{\"app_version\":\"{}\"}}\n", env!("CARGO_PKG_VERSION")),
                "{} on dev",
                full
            );
        }
        // A steady-state sync writes nothing new.
        fx.sync_main();
        let rows = participants_activity(&fx.main_db, &gb(), fx.main_repo).unwrap();
        let by_login: HashMap<String, Option<String>> = rows
            .iter()
            .map(|r| (r.login.to_ascii_lowercase(), r.app_version.clone()))
            .collect();
        let want = Some(env!("CARGO_PKG_VERSION").to_string());
        assert_eq!(by_login.get("owner"), Some(&want));
        assert_eq!(by_login.get("helper"), Some(&want));
    }

    // ----- owner side ---------------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn main_commits_the_current_branch_and_pushes() {
        let fx = two_installs();
        fx.enable_main();
        assert!(fx
            .remote_file("dev", ".sdh/project.json")
            .unwrap()
            .contains("\"Owner\""));

        write(&fx.main_dir, "docs/todo.md", &todo(&["T-000001"]));
        let out = fx.sync_main();
        assert_eq!(out.committed, vec!["api".to_string()]);
        assert!(fx
            .remote_file("dev", "docs/todo.md")
            .unwrap()
            .contains("T-000001"));
        // The commit carries the SDH author and the participant trailer.
        let body = g(&fx.main_dir, &["log", "-1", "--format=%an|%B"]);
        assert!(
            body.starts_with("Solo Dev Hub|chore(sdh-sync): sync shared files"),
            "{}",
            body
        );
        assert!(body.contains("SDH-Participant: Owner"), "{}", body);
        // Nothing left to do: a second sync commits nothing and reports nothing.
        let again = fx.sync_main();
        assert!(again.committed.is_empty());
        assert!(again.issues.is_empty(), "{:?}", again.issues);
        // master was never touched.
        assert_eq!(
            fx.remote_rev("master").unwrap(),
            g(&fx.main_dir, &["rev-parse", "master"])
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn main_plumbs_a_merged_todo_into_a_participant_branch() {
        let fx = two_installs();
        // This fixture calls shared phases directly, bypassing the project
        // sync that normally renders these attributes before committing.
        write(
            &fx.main_dir,
            ".gitattributes",
            &format!("{}\n", SHARED_ATTRIBUTE_LINES.join("\n")),
        );
        g(&fx.main_dir, &["add", ".gitattributes"]);
        g(&fx.main_dir, &["commit", "-qm", "shared merge attributes"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        fx.make_participant();
        assert!(g(&fx.main_dir, &["check-attr", "merge", "--", CLOCK_REL])
            .ends_with(": merge: sdhclocks"));
        // The helper adds a task on its own branch.
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        fx.sync_helper();
        assert!(fx
            .remote_file("helper-dev", "docs/todo.md")
            .unwrap()
            .contains("T-500000"));
        assert!(fx
            .remote_file("dev", "docs/todo.md")
            .unwrap()
            .contains("T-500000"));
        fx.sync_main(); // main's dev fast-forwards to the helper's task
        crate::sync::shared_e2e_tests::arm_driver(&fx.main_dir);
        assert!(fs::read_to_string(fx.main_dir.join("docs/todo.md"))
            .unwrap()
            .contains("T-500000"));
        // Main also wrote the structure file into the participant's branch; the
        // helper's next sync fast-forwards onto it (its files are not modified).
        fx.sync_helper();
        assert!(fx.helper_dir.join(".sdh/project.json").exists());
        assert_eq!(fx.helper_status(), None);

        // The helper adds one more and pushes; main adds its own, unsynced.
        write(
            &fx.helper_dir,
            "docs/todo.md",
            &todo(&["T-500000", "T-500001"]),
        );
        fx.sync_helper();
        write(
            &fx.main_dir,
            "docs/todo.md",
            &todo(&["T-000001", "T-500000"]),
        );
        let out = fx.sync_main();
        assert!(out.committed.contains(&"api".to_string()));

        let helper_todo = fx.remote_file("helper-dev", "docs/todo.md").unwrap();
        for id in ["T-000001", "T-500000", "T-500001"] {
            assert!(
                helper_todo.contains(id),
                "participant branch lacks {}:\n{}",
                id,
                helper_todo
            );
        }
        // The dirty owner checkout deferred the merge, but the shared
        // payload already reached origin/dev on top of the helper's push.
        assert_eq!(fx.main_status(), None);
        assert!(
            out.issues.is_empty(),
            "a successful detached publish must not warn: {:?}",
            out.issues
        );
        let dev_todo = fx.remote_file("dev", "docs/todo.md").unwrap();
        for id in ["T-000001", "T-500000", "T-500001"] {
            assert!(dev_todo.contains(id), "origin/dev lacks {id}:\n{dev_todo}");
        }
        // Neither checkout was touched by the plumbing.
        assert_eq!(
            g(&fx.helper_dir, &["branch", "--show-current"]),
            "helper-dev"
        );
        assert_eq!(g(&fx.main_dir, &["branch", "--show-current"]), "dev");

        // T-000248: the NEXT sync finds clean shared paths (the todo was
        // committed by the pass above) and merges the divergence itself —
        // no Merge button click.
        let out = fx.sync_main();
        assert_eq!(fx.main_status(), None, "{:?}", out.issues);
        assert_eq!(fx.main_status_detail(), None);
        assert!(out.committed.contains(&"api".to_string()));
        let parents = g(&fx.main_dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
        assert_eq!(
            parents.split_whitespace().count(),
            3,
            "expected a merge commit on dev: {}",
            parents
        );
        for id in ["T-000001", "T-500000", "T-500001"] {
            assert!(
                fx.remote_file("dev", "docs/todo.md").unwrap().contains(id),
                "origin/dev lacks {} after the auto-merge",
                id
            );
        }
        assert_eq!(g(&fx.main_dir, &["branch", "--show-current"]), "dev");
    }

    // ----- contributor side -----------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn contributor_commits_own_branch_and_mains_dev_never_master() {
        let fx = two_installs();
        fx.make_participant();
        let master = fx.remote_rev("master").unwrap();
        assert_eq!(
            fx.helper_db
                .get_shared_state(fx.helper_repo)
                .unwrap()
                .shared_role
                .as_deref(),
            Some("contributor")
        );

        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        write(&fx.helper_dir, "docs/server-api/api.md", "# API\n");
        write(&fx.helper_dir, "src/lib.rs", "// code\n");
        let out = fx.sync_helper();
        assert_eq!(out.committed, vec!["api".to_string()]);
        for branch in ["helper-dev", "dev"] {
            assert!(
                fx.remote_file(branch, "docs/todo.md")
                    .unwrap()
                    .contains("T-500000"),
                "{}",
                branch
            );
            assert_eq!(
                fx.remote_file(branch, "docs/server-api/api.md").as_deref(),
                Some("# API\n"),
                "{}",
                branch
            );
            assert_eq!(
                fx.remote_file(branch, "src/lib.rs"),
                None,
                "code must never travel ({})",
                branch
            );
        }
        assert_eq!(fx.remote_rev("master").unwrap(), master);
        assert!(fx.helper_status().is_none(), "{:?}", fx.helper_status());
        // The local code file is still just an untracked file.
        assert!(g(&fx.helper_dir, &["status", "--porcelain"]).contains("src/"));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn contributor_without_an_own_branch_commits_nothing() {
        let fx = two_installs();
        fx.make_participant();
        fx.helper_db
            .set_autocommit_branch(fx.helper_repo, None)
            .unwrap();
        let dev_before = fx.remote_rev("dev").unwrap();
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        let out = fx.sync_helper();
        assert!(out.committed.is_empty());
        assert_eq!(fx.remote_rev("dev").unwrap(), dev_before);
        assert_eq!(fx.helper_status().as_deref(), Some("no_own_branch"));
        assert!(codes(&out).contains(&Code::SharedNoOwnBranch));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn pending_on_dev_publishes_request_and_receives_approval() {
        let fx = two_installs();
        // The helper sits on `dev` and names it as its branch — the request
        // must still ride out and the approval come back by sync alone.
        g(&fx.helper_dir, &["checkout", "-q", "dev"]);
        fx.helper_db
            .set_autocommit_branch(fx.helper_repo, Some("dev"))
            .unwrap();
        fx.enable_main();
        let before = fx.remote_rev("dev").unwrap();

        let out = fx.sync_helper();
        assert_eq!(fx.helper_status().as_deref(), Some("pending_approval"));
        assert!(codes(&out).contains(&Code::SharedPendingApproval));
        let req = fx.remote_file("dev", ".sdh/requests/helper.json").unwrap();
        assert!(
            req.contains("\"branch\":\"dev\"") || req.contains("\"branch\": \"dev\""),
            "{req}"
        );

        // The owner's sync merges the request into its checkout; approving
        // names `dev` — a participant on dev is legal — and the approval
        // commits + pushes itself to origin/dev.
        fx.sync_main();
        approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
        assert_ne!(fx.remote_rev("dev").unwrap(), before);

        // The next helper sync merges the approval into the checked-out dev —
        // no manual `git pull`: the worktree structure flips to contributor.
        fx.sync_helper();
        assert_eq!(fx.helper_status(), None, "{:?}", fx.helper_status_detail());
        let s = get_repo_structure(&fx.helper_db, Some(&gb()), fx.helper_repo)
            .unwrap()
            .unwrap();
        assert_eq!(s.participants.len(), 1);
        assert_eq!(s.participants[0].login, "helper");
        let worktree_s = std::fs::read_to_string(fx.helper_dir.join(".sdh/project.json")).unwrap();
        assert!(worktree_s.contains("\"helper\""), "{worktree_s}");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn contributor_without_own_branch_on_dev_receives_merges() {
        let fx = two_installs();
        fx.make_participant();
        fx.helper_db
            .set_autocommit_branch(fx.helper_repo, None)
            .unwrap();
        g(&fx.helper_dir, &["checkout", "-q", "dev"]);

        // The owner publishes a task-file change on dev.
        write(
            &fx.main_dir,
            "docs/todo.md",
            &todo(&["T-000001", "T-500000"]),
        );
        fx.sync_main();
        let remote_dev = fx.remote_rev("dev").unwrap();

        // The merge-only install still receives the change — as a
        // fast-forward, not by publishing anything.
        let out = fx.sync_helper();
        assert!(out.committed.is_empty(), "{:?}", out.committed);
        assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev);
        assert!(std::fs::read_to_string(fx.helper_dir.join("docs/todo.md"))
            .unwrap()
            .contains("T-000001"));
        // And the remote gained nothing from the helper.
        assert_eq!(fx.remote_rev("dev").unwrap(), remote_dev);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_only_version_file_dirt_does_not_deadlock() {
        let fx = two_installs();
        fx.make_participant();
        fx.helper_db
            .set_autocommit_branch(fx.helper_repo, None)
            .unwrap();
        g(&fx.helper_dir, &["checkout", "-q", "dev"]);

        // Pre-existing residue on the install's own version file (written by
        // an older version, or a second install under the same login that
        // changed it on dev) must reconcile, not deadlock: the incoming tree
        // does not touch it, so the dirt is ignorable.
        write(
            &fx.helper_dir,
            ".sdh/app-versions/helper.json",
            "{\"app_version\":\"9.9.9-dirty\"}\n",
        );

        write(
            &fx.main_dir,
            "docs/todo.md",
            &todo(&["T-000002", "T-500000"]),
        );
        fx.sync_main();
        let remote_dev = fx.remote_rev("dev").unwrap();

        let out = fx.sync_helper();
        assert!(
            !codes(&out).contains(&Code::SharedMergeDeferred),
            "{:?}",
            out.issues
        );
        assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev);
        assert!(std::fs::read_to_string(fx.helper_dir.join("docs/todo.md"))
            .unwrap()
            .contains("T-000002"));

        // The incoming tree CHANGING the version file (another install under
        // the same login) reconciles the residue and merges too.
        write(
            &fx.helper_dir,
            ".sdh/app-versions/helper.json",
            "{\"app_version\":\"8.8.8-dirty-again\"}\n",
        );
        write(
            &fx.main_dir,
            ".sdh/app-versions/helper.json",
            "{\"app_version\":\"7.7.7\"}\n",
        );
        g(
            &fx.main_dir,
            &["add", "-f", ".sdh/app-versions/helper.json"],
        );
        g(&fx.main_dir, &["commit", "-q", "-m", "same-login version"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        let remote_dev2 = fx.remote_rev("dev").unwrap();
        let out2 = fx.sync_helper();
        assert!(
            !codes(&out2).contains(&Code::SharedMergeDeferred),
            "{:?}",
            out2.issues
        );
        assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev2);
        // The merge installed the incoming bytes; residue did not block it.
        assert!(
            std::fs::read_to_string(fx.helper_dir.join(".sdh/app-versions/helper.json"))
                .unwrap()
                .contains("7.7.7")
        );

        // The incoming tree DELETING the version file reconciles residue too:
        // the file is restored to HEAD for the merge, then deleted by it.
        write(
            &fx.helper_dir,
            ".sdh/app-versions/helper.json",
            "{\"app_version\":\"6.6.6-dirty-thrice\"}\n",
        );
        g(&fx.main_dir, &["rm", "-q", ".sdh/app-versions/helper.json"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "drop version file"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        let remote_dev3 = fx.remote_rev("dev").unwrap();
        let out3 = fx.sync_helper();
        assert!(
            !codes(&out3).contains(&Code::SharedMergeDeferred),
            "{:?}",
            out3.issues
        );
        assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev3);
        assert!(!fx.helper_dir.join(".sdh/app-versions/helper.json").exists());

        // Untracked residue under the same path vs an incoming add: the stale
        // copy is dropped so the merge can install the tracked one.
        write(
            &fx.helper_dir,
            ".sdh/app-versions/helper.json",
            "{\"app_version\":\"5.5.5-untracked\"}\n",
        );
        write(
            &fx.main_dir,
            ".sdh/app-versions/helper.json",
            "{\"app_version\":\"4.4.4\"}\n",
        );
        g(
            &fx.main_dir,
            &["add", "-f", ".sdh/app-versions/helper.json"],
        );
        g(&fx.main_dir, &["commit", "-q", "-m", "re-add version file"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        let remote_dev4 = fx.remote_rev("dev").unwrap();
        let out4 = fx.sync_helper();
        assert!(
            !codes(&out4).contains(&Code::SharedMergeDeferred),
            "{:?}",
            out4.issues
        );
        assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev4);
        assert!(
            std::fs::read_to_string(fx.helper_dir.join(".sdh/app-versions/helper.json"))
                .unwrap()
                .contains("4.4.4")
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_only_foreign_dirt_defers_with_a_note() {
        let fx = two_installs();
        fx.make_participant();
        fx.helper_db
            .set_autocommit_branch(fx.helper_repo, None)
            .unwrap();
        g(&fx.helper_dir, &["checkout", "-q", "dev"]);
        // A shared path beyond the version file is dirty — the merge defers.
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        g(&fx.helper_dir, &["add", "docs/todo.md"]);
        g(&fx.helper_dir, &["commit", "-q", "-m", "helper edit"]);
        write(
            &fx.helper_dir,
            "docs/todo.md",
            &todo(&["T-500000", "T-500001"]),
        );

        write(
            &fx.main_dir,
            "docs/todo.md",
            &todo(&["T-000003", "T-500000"]),
        );
        fx.sync_main();
        let remote_dev = fx.remote_rev("dev").unwrap();

        let out = fx.sync_helper();
        assert!(
            codes(&out).contains(&Code::SharedMergeDeferred),
            "{:?}",
            out.issues
        );
        assert_ne!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev);
    }

    /// A new commit holding `content` of `path` pushed straight onto
    /// `origin/dev`'s tip from the helper clone — the stale writer of the
    /// T-000260 scenario (an install that publishes file bytes the shared
    /// timeline already superseded). The helper's own checkout is restored
    /// to `back` afterwards.
    fn push_onto_remote_dev(fx: &TwoInstalls, path: &str, content: &str, back: &str) {
        g(&fx.helper_dir, &["fetch", "-q", "origin"]);
        g(
            &fx.helper_dir,
            &["checkout", "-q", "--detach", "origin/dev"],
        );
        write(&fx.helper_dir, path, content);
        g(&fx.helper_dir, &["add", "-f", path]);
        g(&fx.helper_dir, &["commit", "-q", "-m", "stale writer"]);
        g(&fx.helper_dir, &["push", "-q", "origin", "HEAD:dev"]);
        g(&fx.helper_dir, &["checkout", "-q", back]);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_stale_remote_task_file_is_refused_then_repaired() {
        let fx = two_installs();
        fx.enable_main();

        // v1 is published, then superseded by v2 — the shared timeline
        // knows both states behind the merge-base. The files differ by the
        // TEXT of one row and of the version header — present-vs-present,
        // so a restore is provably stale (a removed row would be T-000255's
        // deletion, never this gate).
        let v1 = "## v1.0.0 \u{2014} alpha\n\n\
            - [ ] T-000001 | first text | 1 | low | open | 2026-10-01\n";
        let v2 = "## v1.0.0 \u{2014} beta\n\n\
            - [ ] T-000001 | second text | 1 | low | open | 2026-10-01\n";
        write(&fx.main_dir, "docs/todo.md", v1);
        fx.sync_main();
        write(&fx.main_dir, "docs/todo.md", v2);
        fx.sync_main();
        let local_tip = g(&fx.main_dir, &["rev-parse", "dev"]);

        // The stale writer restores v1's bytes on a DESCENDANT of the
        // remote tip — the shape merge-ort's `ours == base` shortcut would
        // adopt silently.
        push_onto_remote_dev(&fx, "docs/todo.md", v1, "helper-dev");
        let stale_tip = fx.remote_rev("dev").unwrap();

        let out = fx.sync_main();
        assert!(
            codes(&out).contains(&Code::SharedRemoteFileStale),
            "{:?}",
            out.issues
        );
        assert_eq!(fx.main_status().as_deref(), Some("remote_file_stale"));
        let detail = fx.main_status_detail().unwrap();
        assert!(detail.contains("docs/todo.md"), "{detail}");
        // Local never adopted the stale commit …
        assert_eq!(g(&fx.main_dir, &["rev-parse", "dev"]), local_tip);
        // … and the same pass already repaired the remote: our fresh bytes
        // on top of the stale tip — no force-push, no merge of stale
        // content.
        let remote = fx.remote_file("dev", "docs/todo.md").unwrap();
        assert!(remote.contains("second text"), "{remote}");
        let new_tip = fx.remote_rev("dev").unwrap();
        g(
            &fx.origin,
            &["merge-base", "--is-ancestor", &stale_tip, &new_tip],
        );

        // The next pass fast-forwards onto the repair commit and the
        // verdict clears itself.
        fx.sync_main();
        assert_eq!(fx.main_status(), None);
        assert_eq!(g(&fx.main_dir, &["rev-parse", "dev"]), new_tip);
        assert!(std::fs::read_to_string(fx.main_dir.join("docs/todo.md"))
            .unwrap()
            .contains("second text"));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_remote_entity_level_revert_is_flagged_too() {
        let fx = two_installs();
        fx.enable_main();

        // v1 → v2 edits one row AND adds another. The remote's tip file is
        // neither v1 nor v2: the new row kept, the edited row reverted — a
        // hybrid whose file bytes are new but whose ENTITY state predates
        // the merge-base's own.
        let v1 = todo(&["T-000001"]);
        let v2 = "## v1.0.0 \u{2014} first\n\n\
            - [ ] T-000001 | edited | 1 | low | open | 2026-10-01\n\
            - [ ] T-000009 | task T-000009 | 1 | low | open | 2026-10-01\n";
        let hybrid = "## v1.0.0 \u{2014} first\n\n\
            - [ ] T-000001 | task T-000001 | 1 | low | open | 2026-10-01\n\
            - [ ] T-000009 | task T-000009 | 1 | low | open | 2026-10-01\n";
        write(&fx.main_dir, "docs/todo.md", &v1);
        fx.sync_main();
        write(&fx.main_dir, "docs/todo.md", v2);
        fx.sync_main();
        let local_tip = g(&fx.main_dir, &["rev-parse", "dev"]);

        push_onto_remote_dev(&fx, "docs/todo.md", hybrid, "helper-dev");
        let out = fx.sync_main();
        assert!(
            codes(&out).contains(&Code::SharedRemoteFileStale),
            "{:?}",
            out.issues
        );
        assert_eq!(fx.main_status().as_deref(), Some("remote_file_stale"));
        assert_eq!(g(&fx.main_dir, &["rev-parse", "dev"]), local_tip);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_remote_readd_with_identical_text_is_not_stale() {
        let fx = two_installs();
        fx.enable_main();

        write(&fx.main_dir, "docs/todo.md", &todo(&["T-000001"]));
        fx.sync_main();
        // The file leaves the timeline entirely — a re-add later is never
        // stale (presence/absence stays T-000255's business).
        g(&fx.main_dir, &["rm", "-q", "docs/todo.md"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "drop todo"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);

        push_onto_remote_dev(&fx, "docs/todo.md", &todo(&["T-000001"]), "helper-dev");
        let out = fx.sync_main();
        assert!(
            !codes(&out).contains(&Code::SharedRemoteFileStale),
            "{:?}",
            out.issues
        );
        assert_eq!(fx.main_status(), None);
        assert_eq!(
            g(&fx.main_dir, &["rev-parse", "dev"]),
            fx.remote_rev("dev").unwrap()
        );
        assert!(fx.main_dir.join("docs/todo.md").exists());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_merge_only_install_reports_stale_and_waits_for_the_publisher() {
        let fx = two_installs();
        fx.make_participant();
        fx.helper_db
            .set_autocommit_branch(fx.helper_repo, None)
            .unwrap();
        g(&fx.helper_dir, &["checkout", "-q", "dev"]);

        let v1 = "## v1.0.0 \u{2014} alpha\n\n\
            - [ ] T-000001 | first text | 1 | low | open | 2026-10-01\n";
        let v2 = "## v1.0.0 \u{2014} beta\n\n\
            - [ ] T-000001 | second text | 1 | low | open | 2026-10-01\n";
        write(&fx.main_dir, "docs/todo.md", v1);
        fx.sync_main();
        write(&fx.main_dir, "docs/todo.md", v2);
        fx.sync_main();
        fx.sync_helper(); // the merge-only install receives v2
        let helper_tip = g(&fx.helper_dir, &["rev-parse", "dev"]);

        push_onto_remote_dev(&fx, "docs/todo.md", v1, "dev");
        let stale_tip = fx.remote_rev("dev").unwrap();

        let out = fx.sync_helper();
        assert!(
            codes(&out).contains(&Code::SharedRemoteFileStale),
            "{:?}",
            out.issues
        );
        assert_eq!(fx.helper_status().as_deref(), Some("remote_file_stale"));
        // A merge-only install repairs nothing: the remote tip is still the
        // stale writer's, the local tip never moved.
        assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), helper_tip);
        assert_eq!(fx.remote_rev("dev").unwrap(), stale_tip);

        // The owner syncs — a publishing role — and repairs the remote.
        fx.sync_main();
        assert!(fx
            .remote_file("dev", "docs/todo.md")
            .unwrap()
            .contains("second text"));

        // The helper's next pass receives the repair and the stale verdict
        // clears — only this install's standing `no_own_branch` advisory
        // (it publishes nothing) remains.
        fx.sync_helper();
        assert_eq!(fx.helper_status().as_deref(), Some("no_own_branch"));
        assert_eq!(
            g(&fx.helper_dir, &["rev-parse", "dev"]),
            fx.remote_rev("dev").unwrap()
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn pending_helper_sends_only_its_request_to_mains_dev() {
        let fx = two_installs();
        fx.enable_main();
        let before = fx.remote_rev("dev").unwrap();
        let head_before = g(&fx.helper_dir, &["rev-parse", "HEAD"]);
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        write(&fx.helper_dir, "docs/server-api/api.md", "# API\n");
        // T-000243: a spec file of a pending helper never travels either,
        // whatever the specs flag says.
        write(&fx.helper_dir, "docs/superpowers/specs/p.md", "# p\n");
        let out = fx.sync_helper();

        let changed = g(&fx.origin, &["diff", "--name-only", &before, "dev"]);
        assert_eq!(
            changed.lines().collect::<Vec<_>>(),
            vec![".sdh/app-versions/helper.json", ".sdh/requests/helper.json"]
        );
        assert!(fx
            .remote_file("dev", ".sdh/requests/helper.json")
            .unwrap()
            .contains("helper-dev"));
        assert_eq!(fx.remote_rev("helper-dev"), None);
        assert_eq!(g(&fx.helper_dir, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(fx.helper_status().as_deref(), Some("pending_approval"));
        assert!(codes(&out).contains(&Code::SharedPendingApproval));
        // Reported once: the next sync raises nothing new.
        assert!(fx.sync_helper().issues.is_empty());
        // The helper joined the project locally from the owner's structure.
        let repo = fx.helper_db.get_repository(fx.helper_repo).unwrap();
        assert_eq!(repo.role.as_deref(), Some("server"));
        assert!(repo.project_id.is_some());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn approval_makes_the_pending_helper_a_contributor() {
        let fx = two_installs();
        fx.make_participant_via_syncs();
        let s = get_repo_structure(&fx.main_db, Some(&gb()), fx.main_repo)
            .unwrap()
            .unwrap();
        assert_eq!(s.participants.len(), 1);
        assert_eq!(s.participants[0].login, "helper");
        assert_eq!(s.participants[0].band_start, 500_000);
        // The request file is gone from main's checkout and from the remote.
        assert!(!fx.main_dir.join(".sdh/requests/helper.json").exists());
        assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
        assert!(list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo)
            .unwrap()
            .is_empty());
        // The helper's leftover request file is cleaned up and its status is clear.
        assert!(!fx.helper_dir.join(".sdh/requests/helper.json").exists());
        assert_eq!(fx.helper_status(), None);
    }

    // ----- statuses ---------------------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn protected_branch_push_is_reported_once() {
        let fx = two_installs();
        fx.make_participant();
        // An `update` hook decides per ref (a pre-receive hook would decline
        // every ref of the push at once).
        let hook = fx.origin.join("hooks/update");
        fs::write(
            &hook,
            "#!/bin/sh\nif [ \"$1\" = \"refs/heads/dev\" ]; then\n  echo \"error: GH006: Protected branch update failed for $1\" >&2\n  exit 1\nfi\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let dev_before = fx.remote_rev("dev").unwrap();

        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        let first = fx.sync_helper();
        assert_eq!(fx.helper_status().as_deref(), Some("push_rejected"));
        // The UI names the branch the push was refused on (T-000223).
        let detail: serde_json::Value =
            serde_json::from_str(&fx.helper_status_detail().unwrap()).unwrap();
        assert_eq!(detail["branch"], "dev");
        assert!(detail["message"].as_str().unwrap().contains("GH006"));
        assert_eq!(
            codes(&first)
                .iter()
                .filter(|c| **c == Code::SharedPushRejected)
                .count(),
            1,
            "{:?}",
            first.issues
        );
        assert!(first
            .issues
            .iter()
            .any(|i| i.detail.as_deref().is_some_and(|d| d.contains("GH006"))));
        // The own branch still went through; main's dev did not move.
        assert!(fx.remote_file("helper-dev", "docs/todo.md").is_some());
        assert_eq!(fx.remote_rev("dev").unwrap(), dev_before);

        let second = fx.sync_helper();
        assert!(
            !codes(&second).contains(&Code::SharedPushRejected),
            "toast on appearance only: {:?}",
            second.issues
        );
        assert_eq!(fx.helper_status().as_deref(), Some("push_rejected"));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    /// T-000248: a clean divergence of the CURRENT branch merges itself in
    /// the same pass — no `needs_manual_merge`, no Merge button. T-000256:
    /// the publication onto origin/dev is shared-only — the private source
    /// file stays local; a repeated pass stays a no-op.
    fn diverged_current_branch_auto_merges_without_the_button() {
        let fx = two_installs();
        fx.enable_main();
        fx.sync_helper(); // pending: pushes its request to origin/dev
                          // Main commits code locally, unpushed.
        write(&fx.main_dir, "src.rs", "fn main() {}\n");
        g(&fx.main_dir, &["add", "src.rs"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "code"]);
        let out = fx.sync_main();
        assert_eq!(fx.main_status(), None);
        assert_eq!(fx.main_status_detail(), None);
        assert!(out
            .issues
            .iter()
            .all(|i| i.code != Code::SharedNeedsManualMerge));
        // The merge counts as this pass's commit even with no sync commit.
        assert!(out.committed.contains(&"api".to_string()));
        // The merge commit on the checked-out dev has two parents and both
        // sides' files; phase B pushed it in the same pass.
        let parents = g(&fx.main_dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
        assert_eq!(
            parents.split_whitespace().count(),
            3,
            "expected a merge commit: {}",
            parents
        );
        assert!(fx.main_dir.join(".sdh/requests/helper.json").exists());
        // T-000256: the merge carries the private file locally, but the
        // publication is shared-only — `src.rs` stays off the remote until
        // the owner pushes dev themselves. The shared request does ride.
        assert!(fx.remote_file("dev", "src.rs").is_none());
        assert!(fx.remote_file("dev", ".sdh/requests/helper.json").is_some());

        // The button agrees nothing is left, and the next pass merges again.
        let res = merge_shared_upstream(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert_eq!(res.outcome, "up_to_date");
        let merges_before = g(&fx.main_dir, &["rev-list", "--merges", "--count", "HEAD"]);
        fx.sync_main();
        assert_eq!(fx.main_status(), None);
        assert_eq!(
            g(&fx.main_dir, &["rev-list", "--merges", "--count", "HEAD"]),
            merges_before,
            "a repeated sync must not create a second merge"
        );
    }

    /// T-000248: a REAL conflict on the current branch keeps the manual
    /// gate — the sync's merge attempt is aborted and verified restored
    /// (HEAD, index, bytes), the status names the conflicting file, and the
    /// Merge button reports the same conflict. A hand-resolved merge then
    /// converges on the next sync.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn conflicting_edit_on_current_branch_keeps_the_manual_gate() {
        let fx = two_installs();
        fx.enable_main();
        write(&fx.main_dir, "src.rs", "fn main() { /* base */ }\n");
        g(&fx.main_dir, &["add", "src.rs"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "base code"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        // The remote side edits the same line (stands in for the helper).
        g(&fx.helper_dir, &["fetch", "-q", "origin", "dev"]);
        g(
            &fx.helper_dir,
            &["checkout", "-q", "-B", "dev", "FETCH_HEAD"],
        );
        write(&fx.helper_dir, "src.rs", "fn main() { /* helper */ }\n");
        g(&fx.helper_dir, &["add", "src.rs"]);
        g(&fx.helper_dir, &["commit", "-q", "-m", "helper code"]);
        g(&fx.helper_dir, &["push", "-q", "origin", "dev"]);
        // Main edits the same line without pushing.
        write(&fx.main_dir, "src.rs", "fn main() { /* owner */ }\n");
        g(&fx.main_dir, &["add", "src.rs"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "owner code"]);
        let head_before = g(&fx.main_dir, &["rev-parse", "HEAD"]);
        let src_before = fs::read_to_string(fx.main_dir.join("src.rs")).unwrap();

        let out = fx.sync_main();
        assert_eq!(fx.main_status().as_deref(), Some("needs_manual_merge"));
        let detail = out
            .issues
            .iter()
            .find(|i| i.code == Code::SharedNeedsManualMerge)
            .and_then(|i| i.detail.clone())
            .unwrap_or_default();
        assert!(
            detail.contains("src.rs"),
            "the issue names the conflicting file: {}",
            detail
        );
        // Verified restored: same HEAD, no MERGE_HEAD, clean index, original
        // bytes.
        assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), head_before);
        assert!(!fx.main_dir.join(".git/MERGE_HEAD").exists());
        g(&fx.main_dir, &["diff", "--cached", "--quiet"]);
        assert_eq!(
            fs::read_to_string(fx.main_dir.join("src.rs")).unwrap(),
            src_before
        );

        // The button reports the same conflict and restores the same way.
        let res = merge_shared_upstream(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert_eq!(res.outcome, "conflict");
        assert!(res.files.iter().any(|f| f == "src.rs"), "{:?}", res.files);
        assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), head_before);
        assert!(!fx.main_dir.join(".git/MERGE_HEAD").exists());
        assert_eq!(
            fs::read_to_string(fx.main_dir.join("src.rs")).unwrap(),
            src_before
        );

        // The user resolves it by hand; the next sync clears everything.
        let m = g_may_fail(&fx.main_dir, &["merge", "origin/dev"]);
        assert!(
            !m.status.success(),
            "expected the manual merge to conflict too"
        );
        write(&fx.main_dir, "src.rs", "fn main() { /* union */ }\n");
        g(&fx.main_dir, &["add", "src.rs"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "resolve src.rs"]);
        let dev_before = fx.remote_rev("dev").unwrap();
        fx.sync_main();
        assert_eq!(fx.main_status(), None);
        assert_eq!(fx.main_status_detail(), None);
        // T-000256: the resolved PRIVATE file stays local — the remote keeps
        // the helper's copy until the owner pushes dev themselves. The union
        // holds in the owner's tree, and the remote only ever moved forward.
        assert_eq!(
            fs::read_to_string(fx.main_dir.join("src.rs")).unwrap(),
            "fn main() { /* union */ }\n"
        );
        assert_eq!(
            fx.remote_file("dev", "src.rs").as_deref(),
            Some("fn main() { /* helper */ }\n")
        );
        let new_dev = fx.remote_rev("dev").unwrap();
        g(
            &fx.origin,
            &["merge-base", "--is-ancestor", &dev_before, &new_dev],
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn untrusted_structure_sets_a_status_and_commits_nothing() {
        let fx = two_installs();
        // A structure that names somebody else as the repo owner.
        write(
            &fx.main_dir,
            ".sdh/project.json",
            r#"{"format":1,"project":{"name":"Acme","type":"standard"},"main":{"login":"Mallory","dev_branch":"dev"},"repos":[{"github":"Owner/api","role":"server"}],"microservices":[],"participants":[]}"#,
        );
        g(&fx.main_dir, &["add", ".sdh"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "structure"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        let dev_before = fx.remote_rev("dev").unwrap();
        let head_before = g(&fx.helper_dir, &["rev-parse", "HEAD"]);

        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        let out = fx.sync_helper();
        assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));
        // The reason is kept for the UI line.
        assert!(fx
            .helper_status_detail()
            .is_some_and(|d| d.contains("main is not the repo owner")));
        let issue = out
            .issues
            .iter()
            .find(|i| i.code == Code::SharedUntrusted)
            .unwrap();
        assert!(issue.detail.is_some());
        assert!(out.committed.is_empty());
        assert_eq!(fx.remote_rev("dev").unwrap(), dev_before);
        assert_eq!(fx.remote_rev("helper-dev"), None);
        assert_eq!(g(&fx.helper_dir, &["rev-parse", "HEAD"]), head_before);
        // The repo did not join anything locally.
        assert!(fx
            .helper_db
            .get_repository(fx.helper_repo)
            .unwrap()
            .project_id
            .is_none());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn no_login_marks_a_shared_repo_and_skips_it() {
        let fx = two_installs();
        fx.enable_main();
        fx.main_db.delete_setting("github_login").unwrap();
        let out = fx.sync_main();
        assert_eq!(fx.main_status().as_deref(), Some("shared_no_login"));
        assert!(codes(&out).contains(&Code::SharedNoLogin));
        assert!(fx.sync_main().issues.is_empty());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_repo_that_stops_being_shared_becomes_ordinary_again() {
        let fx = two_installs();
        fx.make_participant();
        assert!(is_shared_repo(&fx.helper_db, fx.helper_repo));
        // The owner removes the structure from the remote.
        g(&fx.main_dir, &["rm", "-q", "-r", ".sdh"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "unshare"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        fx.sync_helper();
        let st = fx.helper_db.get_shared_state(fx.helper_repo).unwrap();
        assert_eq!(st.shared_role, None);
        assert!(!is_shared_repo(&fx.helper_db, fx.helper_repo));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn phase_a_leaves_ordinary_repos_alone() {
        let fx = two_installs();
        let sync = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
        assert!(sync.handled.is_empty());
        let out = sync.finish(&fx.main_db, Some(&gb()));
        assert!(out.issues.is_empty());
        assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
    }

    // ----- switching on and off ----------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn preflight_finds_a_user_section_line_and_enable_removes_exactly_it() {
        let fx = two_installs();
        write(
            &fx.main_dir,
            ".gitignore",
            "node_modules\ndocs/todo.md\ntarget\n# --- solo-dev-hub:begin ---\ndocs/done.md\n# --- solo-dev-hub:end ---\n",
        );
        let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert_eq!(
            pre.blocking_lines,
            vec![IgnoreLine {
                line_no: 2,
                text: "docs/todo.md".into()
            }],
            "the managed block's own lines are not reported"
        );
        assert!(!pre.missing_project && !pre.missing_dev_branch);

        let err = enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap_err();
        assert!(err.contains("ignore"), "{}", err);
        assert!(
            !fx.main_db
                .get_shared_state(fx.main_repo)
                .unwrap()
                .shared_mode
        );

        enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, true).unwrap();
        assert_eq!(
            fs::read_to_string(fx.main_dir.join(".gitignore")).unwrap(),
            "node_modules\ntarget\n# --- solo-dev-hub:begin ---\ndocs/done.md\n# --- solo-dev-hub:end ---\n"
        );
        let st = fx.main_db.get_shared_state(fx.main_repo).unwrap();
        assert!(st.shared_mode);
        assert_eq!(st.shared_role.as_deref(), Some("main"));
        assert!(fx.main_dir.join(".sdh/project.json").exists());
        assert!(
            g(&fx.main_dir, &["config", "--local", "merge.sdh.driver"]).contains("--merge-driver")
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn preflight_flags_a_missing_project_and_dev_branch_and_enable_refuses() {
        let fx = two_installs();
        fx.main_db
            .set_autocommit_branch(fx.main_repo, None)
            .unwrap();
        fx.main_db
            .assign_repository(fx.main_repo, None, None)
            .unwrap();
        let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(pre.missing_project && pre.missing_dev_branch);
        assert!(enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, true).is_err());
        assert!(
            !fx.main_db
                .get_shared_state(fx.main_repo)
                .unwrap()
                .shared_mode
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn enable_refuses_a_repo_owned_by_somebody_else() {
        let fx = two_installs();
        assert!(enable_shared_mode(&fx.helper_db, &gb(), fx.helper_repo, true).is_err());
        assert!(
            !fx.helper_db
                .get_shared_state(fx.helper_repo)
                .unwrap()
                .shared_mode
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn disable_deletes_the_structure_and_commits_and_pushes_it() {
        let fx = two_installs();
        fx.make_participant();
        assert!(fx.remote_file("dev", ".sdh/project.json").is_some());
        let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(res.pushed, "{:?}", res);
        assert!(!fx.main_dir.join(".sdh").exists());
        assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
        assert_eq!(
            g(&fx.main_dir, &["log", "-1", "--format=%s"]),
            "chore(sdh-sync): remove shared project structure"
        );
        let st = fx.main_db.get_shared_state(fx.main_repo).unwrap();
        assert!(!st.shared_mode && st.shared_role.is_none());
        // The repo is ordinary now: the shared pass ignores it.
        assert!(run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id))
            .handled
            .is_empty());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn disable_from_another_branch_plumbs_the_deletion_into_dev() {
        let fx = two_installs();
        fx.enable_main();
        g(&fx.main_dir, &["checkout", "-q", "-b", "feature"]);
        let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(res.pushed, "{:?}", res);
        assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
        assert_eq!(g(&fx.main_dir, &["branch", "--show-current"]), "feature");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn accept_new_main_branch_clears_the_pin_and_status() {
        let fx = two_installs();
        fx.make_participant();
        let v = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
        assert_eq!(v.pinned_dev_branch.as_deref(), Some("dev"));
        // Refused while the status is not a changed dev branch.
        assert!(accept_new_main_branch(&fx.helper_db, fx.helper_repo).is_err());
        fx.helper_db
            .set_shared_status_with_detail(
                fx.helper_repo,
                Some("shared_untrusted"),
                Some("main is not the repo owner"),
            )
            .unwrap();
        assert!(accept_new_main_branch(&fx.helper_db, fx.helper_repo).is_err());
        // Refused on the owner's own install.
        fx.main_db
            .set_shared_status_with_detail(
                fx.main_repo,
                Some("shared_untrusted"),
                Some("dev_branch_changed:dev\u{2192}next"),
            )
            .unwrap();
        assert!(accept_new_main_branch(&fx.main_db, fx.main_repo).is_err());
        fx.helper_db
            .set_shared_status_with_detail(
                fx.helper_repo,
                Some("shared_untrusted"),
                Some("dev_branch_changed:dev\u{2192}next"),
            )
            .unwrap();
        accept_new_main_branch(&fx.helper_db, fx.helper_repo).unwrap();
        assert_eq!(
            ss::read_shared_import(&fx.helper_db, fx.helper_repo).pinned_dev_branch,
            None
        );
        assert_eq!(fx.helper_status(), None);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn join_requests_are_listed_for_the_owner() {
        let fx = two_installs();
        fx.enable_main();
        fx.sync_helper();
        fx.sync_main();
        let reqs = list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo).unwrap();
        assert_eq!(
            reqs,
            vec![JoinRequest {
                login: "helper".into(),
                branch: "helper-dev".into()
            }]
        );
        // Only the owner can approve.
        assert!(
            approve_join_request(&fx.helper_db, Some(&gb()), fx.helper_repo, "helper").is_err()
        );
        // A pending helper sees the owner's structure from the remote refs.
        let s = get_repo_structure(&fx.helper_db, Some(&gb()), fx.helper_repo)
            .unwrap()
            .unwrap();
        assert_eq!(s.main.login, "Owner");
    }

    // ----- plumbing rules --------------------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn plumbing_is_a_three_way_copy_for_other_shared_files() {
        let fx = two_installs();
        fx.make_participant();
        // Both branches start with an api contract.
        write(&fx.helper_dir, "docs/server-api/api.md", "# v1\n");
        fx.sync_helper();
        fx.sync_main();
        assert_eq!(
            fs::read_to_string(fx.main_dir.join("docs/server-api/api.md")).unwrap(),
            "# v1\n"
        );
        // The helper changes it; main did not touch it: main's push must not
        // revert the helper's branch to main's stale copy.
        write(&fx.helper_dir, "docs/server-api/api.md", "# v2 by helper\n");
        fx.sync_helper();
        fx.sync_main();
        assert_eq!(
            fx.remote_file("helper-dev", "docs/server-api/api.md")
                .as_deref(),
            Some("# v2 by helper\n")
        );
        // Main changes it later: that change reaches the helper's branch.
        write(&fx.main_dir, "docs/server-api/api.md", "# v3 by main\n");
        fx.sync_main();
        assert_eq!(
            fx.remote_file("helper-dev", "docs/server-api/api.md")
                .as_deref(),
            Some("# v3 by main\n")
        );
        // Main deletes it: the deletion reaches the helper's branch too.
        fs::remove_file(fx.main_dir.join("docs/server-api/api.md")).unwrap();
        fx.sync_main();
        assert_eq!(fx.remote_file("helper-dev", "docs/server-api/api.md"), None);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn rule_marker_files_never_travel_with_the_skills_folder() {
        let fx = two_installs();
        fx.enable_main();
        write(&fx.main_dir, "docs/sdh_skills/sdh-x.md", "# rule\n");
        write(&fx.main_dir, "docs/sdh_skills/sdh-x.md.approved", "");
        write(&fx.main_dir, "docs/sdh_skills/sdh-x.md.conflict", "");
        fx.sync_main();
        assert!(fx.remote_file("dev", "docs/sdh_skills/sdh-x.md").is_some());
        assert_eq!(
            fx.remote_file("dev", "docs/sdh_skills/sdh-x.md.approved"),
            None
        );
        assert_eq!(
            fx.remote_file("dev", "docs/sdh_skills/sdh-x.md.conflict"),
            None
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn contributors_never_commit_the_skills_folder() {
        let fx = two_installs();
        fx.make_participant();
        write(&fx.helper_dir, "docs/sdh_skills/sdh-y.md", "# rule\n");
        fx.sync_helper();
        assert_eq!(
            fx.remote_file("helper-dev", "docs/sdh_skills/sdh-y.md"),
            None
        );
        assert_eq!(fx.remote_file("dev", "docs/sdh_skills/sdh-y.md"), None);
    }

    // ----- T-000243: docs/superpowers/ in the shared set -----------------------

    /// Preflight treats the rules that hide the specs folder exactly per the
    /// specs flag: while specs are shared they are blockers a user must confirm
    /// to remove; opted out, the folder is not a shared path and its rules are
    /// the user's own business. A rule of the managed block is never reported.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn preflight_treats_superpowers_rules_per_the_specs_flag() {
        let fx = two_installs();
        // A user rule like this repo's own `superpowers/`: it hides
        // docs/superpowers/ without naming it.
        write(&fx.main_dir, ".gitignore", "superpowers/\n");
        let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert_eq!(
            pre.blocking_lines,
            vec![IgnoreLine {
                line_no: 1,
                text: "superpowers/".into()
            }],
            "while specs are shared, a rule hiding the folder blocks them"
        );
        // The direct spelling is diagnosed the same way.
        write(&fx.main_dir, ".gitignore", "docs/superpowers/\n");
        let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert_eq!(
            pre.blocking_lines,
            vec![IgnoreLine {
                line_no: 1,
                text: "docs/superpowers/".into()
            }]
        );

        // Opted out: the very same rules are no blockers and are not offered
        // for removal — the folder is meant to stay ignored.
        fx.main_db
            .set_repo_share_specs(fx.main_repo, false)
            .unwrap();
        let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(pre.blocking_lines.is_empty(), "{:?}", pre.blocking_lines);
        // And back on, they are blockers again (diagnosed, never auto-removed).
        fx.main_db.set_repo_share_specs(fx.main_repo, true).unwrap();
        let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert_eq!(pre.blocking_lines.len(), 1);

        // A managed-only rule is the sync's own business, not the user's.
        write(
            &fx.main_dir,
            ".gitignore",
            "# --- solo-dev-hub:begin ---\ndocs/superpowers/\n# --- solo-dev-hub:end ---\n",
        );
        let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(pre.blocking_lines.is_empty(), "{:?}", pre.blocking_lines);
    }

    /// Part 1: while the policy shares specs, they travel both ways — the
    /// owner's specs, plans and HTML mockups reach the contributor, the
    /// contributor's own specs reach the owner, and two sides adding different
    /// spec files both survive (no merge driver, different files never collide).
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn specs_travel_between_owner_and_contributor_while_shared() {
        let fx = two_installs();
        fx.make_participant();

        // Owner -> contributor: a spec, a plan and an HTML mockup.
        write(&fx.main_dir, "docs/superpowers/specs/x.md", "# spec\n");
        write(&fx.main_dir, "docs/superpowers/plans/p.md", "# plan\n");
        write(
            &fx.main_dir,
            "docs/superpowers/mockups/m.html",
            "<html><body>mock</body></html>\n",
        );
        fx.sync_main();
        for branch in ["dev", "helper-dev"] {
            for path in [
                "docs/superpowers/specs/x.md",
                "docs/superpowers/plans/p.md",
                "docs/superpowers/mockups/m.html",
            ] {
                assert!(
                    fx.remote_file(branch, path).is_some(),
                    "{} lacks {}",
                    branch,
                    path
                );
            }
        }
        fx.sync_helper();
        assert!(fx.helper_dir.join("docs/superpowers/specs/x.md").is_file());
        assert!(fx
            .helper_dir
            .join("docs/superpowers/mockups/m.html")
            .is_file());

        // Contributor -> owner: its own spec travels back.
        write(
            &fx.helper_dir,
            "docs/superpowers/specs/helper.md",
            "# helper spec\n",
        );
        fx.sync_helper();
        fx.sync_main();
        assert!(fx
            .main_dir
            .join("docs/superpowers/specs/helper.md")
            .is_file());

        // Two sides add DIFFERENT spec files: both survive everywhere.
        write(&fx.main_dir, "docs/superpowers/specs/mine.md", "# mine\n");
        write(
            &fx.helper_dir,
            "docs/superpowers/specs/theirs.md",
            "# theirs\n",
        );
        fx.sync_main();
        fx.sync_helper();
        fx.sync_main();
        fx.sync_helper();
        for branch in ["dev", "helper-dev"] {
            for path in [
                "docs/superpowers/specs/mine.md",
                "docs/superpowers/specs/theirs.md",
            ] {
                assert!(
                    fx.remote_file(branch, path).is_some(),
                    "{} lacks {}",
                    branch,
                    path
                );
            }
        }
        assert!(fx
            .main_dir
            .join("docs/superpowers/specs/theirs.md")
            .is_file());
        // The helper committed `theirs.md` while origin/helper-dev had already
        // taken main's plumbed `mine.md` commit, so its own branch diverged.
        // T-000248: the last `sync_helper` above merged that clean divergence
        // itself (the earlier pass deferred while theirs.md was uncommitted) —
        // no status, no Merge button.
        assert_eq!(fx.helper_status(), None);
        assert_eq!(fx.helper_status_detail(), None);
        // Two sides adding DIFFERENT spec files: the merge keeps both (specs
        // carry no merge driver; different files never collide).
        assert!(fx
            .helper_dir
            .join("docs/superpowers/specs/mine.md")
            .is_file());
        assert!(fx
            .helper_dir
            .join("docs/superpowers/specs/theirs.md")
            .is_file());
        // The button agrees there is nothing left to merge.
        let res = merge_shared_upstream(&fx.helper_db, &gb(), fx.helper_repo).unwrap();
        assert_eq!(res.outcome, "up_to_date");
        // The helper's auto-merge commit is signed as a participant (D4) —
        // `participants_activity` reads that trailer.
        let body = g(
            &fx.helper_dir,
            &["log", "--merges", "-1", "--format=%B", "helper-dev"],
        );
        assert!(
            body.contains("SDH-Participant: helper"),
            "the auto-merge carries the participant trailer: {}",
            body
        );
        fx.sync_helper();
        assert_eq!(fx.helper_status(), None);
        // After the auto-merge both files live on every branch.
        for branch in ["dev", "helper-dev"] {
            for path in [
                "docs/superpowers/specs/mine.md",
                "docs/superpowers/specs/theirs.md",
            ] {
                assert!(fx.remote_file(branch, path).is_some());
            }
        }
    }

    /// Part 2, the owner's case: opting out BEFORE the first specs commit keeps
    /// the folder out of the transport on both installs — nothing under
    /// docs/superpowers/ reaches origin/dev or the participant branch, while
    /// todo keeps travelling and no file is ever tracked.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn specs_opted_out_before_the_first_commit_never_leave_the_install() {
        let fx = two_installs();
        // The owner's choice is stored before sharing is even enabled.
        fx.main_db
            .set_repo_share_specs(fx.main_repo, false)
            .unwrap();
        // T-000243 review: the spec files of both installs exist BEFORE the
        // structure / join syncs, so the first syncs of the transport run over
        // pre-existing files (a bug exposing them at the first render or commit
        // is caught here, not only by files written later).
        write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
        write(&fx.helper_dir, "docs/superpowers/specs/y.md", "# y\n");
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        fx.make_participant();
        // ... and is published in the trusted structure the helper accepts.
        assert!(fx
            .remote_file("dev", ".sdh/project.json")
            .unwrap()
            .contains("\"share_specs\": false"));

        fx.sync_main();
        fx.sync_helper();
        fx.sync_main();

        for branch in ["dev", "helper-dev"] {
            for path in ["docs/superpowers/specs/x.md", "docs/superpowers/specs/y.md"] {
                assert_eq!(
                    fx.remote_file(branch, path),
                    None,
                    "{} must not carry {}",
                    branch,
                    path
                );
            }
            // The contributor-mode backbone is untouched by the flag.
            assert!(fx
                .remote_file(branch, "docs/todo.md")
                .unwrap()
                .contains("T-500000"));
        }
        // Never tracked on either clone.
        assert!(g(&fx.main_dir, &["ls-files", "--", "docs/superpowers/"])
            .trim()
            .is_empty());
        assert!(g(&fx.helper_dir, &["ls-files", "--", "docs/superpowers/"])
            .trim()
            .is_empty());
        // The helper's own database still says the default on: the accepted
        // structure overrode it before any path was computed.
        assert!(
            fx.helper_db
                .get_shared_state(fx.helper_repo)
                .unwrap()
                .share_specs
        );
    }

    /// Part 2, off AFTER specs were committed: the files stay tracked, local
    /// edits stay visible modifications, the history stays reachable — and no
    /// NEW SDH commit carries the folder on the current branch or a recipient
    /// branch, for either role. On resumes sharing.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn off_keeps_committed_specs_tracked_and_out_of_new_sync_commits() {
        let fx = two_installs();
        fx.make_participant();
        write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
        fx.sync_main();
        assert!(fx
            .remote_file("dev", "docs/superpowers/specs/x.md")
            .is_some());
        fx.sync_helper();
        assert!(fx.helper_dir.join("docs/superpowers/specs/x.md").is_file());

        // The owner opts out and edits the file.
        fx.main_db
            .set_repo_share_specs(fx.main_repo, false)
            .unwrap();
        write(
            &fx.main_dir,
            "docs/superpowers/specs/x.md",
            "# x edited by owner\n",
        );
        fx.sync_main();
        // Tracked (off never untracks) and visibly modified, but carried by no
        // new commit: a plain work-tree modification, nothing staged. (`g()`
        // trims the leading space of a porcelain line, so judge via diff.)
        assert_eq!(
            g(&fx.main_dir, &["ls-files", "--", "docs/superpowers/"]).trim(),
            "docs/superpowers/specs/x.md"
        );
        assert_eq!(
            g(
                &fx.main_dir,
                &["diff", "--name-only", "--", "docs/superpowers/"]
            ),
            "docs/superpowers/specs/x.md",
            "the edit stays a visible local modification"
        );
        assert_eq!(
            g(
                &fx.main_dir,
                &["diff", "--cached", "--name-only", "--", "docs/superpowers/"]
            ),
            "",
            "nothing under the folder is staged into a new commit"
        );
        // The edit reached no NEW commit, on the current branch (dev) or the
        // participant branch (helper-dev).
        for branch in ["dev", "helper-dev"] {
            assert_eq!(
                fx.remote_file(branch, "docs/superpowers/specs/x.md")
                    .as_deref(),
                Some("# x\n"),
                "{} must keep the last shared version",
                branch
            );
        }
        // The history of the file is intact.
        assert!(g(
            &fx.main_dir,
            &["log", "--oneline", "--", "docs/superpowers/"]
        )
        .contains("sdh-sync"));

        // The contributor accepts the opt-out from the structure; its own edit
        // stays local too, while todo keeps travelling.
        fx.sync_helper();
        write(
            &fx.helper_dir,
            "docs/superpowers/specs/x.md",
            "# x edited by helper\n",
        );
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500001"]));
        fx.sync_helper();
        for branch in ["helper-dev", "dev"] {
            assert_eq!(
                fx.remote_file(branch, "docs/superpowers/specs/x.md")
                    .as_deref(),
                Some("# x\n")
            );
        }
        assert!(fx
            .remote_file("helper-dev", "docs/todo.md")
            .unwrap()
            .contains("T-500001"));

        // On resumes sharing: the owner's edit finally travels. One more OFF
        // sync first, so dev is up to date with the helper's todo plumb — a
        // dirty specs file is outside the off pathspec, so the fast-forward
        // runs and leaves the work-tree edit alone (the incoming commit never
        // touched the file).
        fx.sync_main();
        assert_eq!(
            fx.remote_file("dev", "docs/superpowers/specs/x.md")
                .as_deref(),
            Some("# x\n"),
            "the off sync still carries no specs"
        );
        fx.main_db.set_repo_share_specs(fx.main_repo, true).unwrap();
        fx.sync_main();
        assert_eq!(
            fx.remote_file("dev", "docs/superpowers/specs/x.md")
                .as_deref(),
            Some("# x edited by owner\n")
        );
    }

    /// A specs commit created while the policy was ON but not yet pushed stays
    /// ours after the owner opts out: the branch is judged by the historical
    /// SDH allow-list, not by the current send set, so the pending commit is
    /// pushed as it is (off filters future commits only).
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_unsent_specs_commit_made_while_on_is_still_ours_after_off() {
        let fx = two_installs();
        fx.make_participant();
        // The push of the participant branch is refused: main's plumbed commit
        // carrying a spec stays local (created, not yet sent).
        let hook = block_pushes_to(&fx, "refs/heads/helper-dev");
        write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
        fx.sync_main();
        assert_eq!(
            fx.remote_file("helper-dev", "docs/superpowers/specs/x.md"),
            None
        );
        fs::remove_file(&hook).unwrap();

        // The owner opts out; the already-created commit is not filtered away.
        fx.main_db
            .set_repo_share_specs(fx.main_repo, false)
            .unwrap();
        fx.sync_main();
        assert_eq!(
            fx.remote_file("helper-dev", "docs/superpowers/specs/x.md")
                .as_deref(),
            Some("# x\n")
        );
    }

    /// A missing (or empty) specs folder on either side is a successful no-op —
    /// no "pathspec did not match" — and a first file then travels normally.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_missing_specs_folder_is_a_noop_and_new_files_then_travel() {
        let fx = two_installs();
        fx.make_participant();
        // No specs folder on either side: both syncs are clean no-ops for the
        // folder — no "pathspec did not match", no bogus commit. (The first
        // owner sync after `make_participant` still plumbs the shared
        // structure into the participant branch, an ordinary transport step
        // that has nothing to do with specs, so `committed` is not asserted.)
        let out = fx.sync_main();
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        for branch in ["dev", "helper-dev"] {
            assert!(
                g(&fx.origin, &["ls-tree", "-r", "--name-only", branch])
                    .lines()
                    .all(|l| !l.starts_with("docs/superpowers/")),
                "{} carries specs without the folder existing",
                branch
            );
        }
        let out = fx.sync_helper();
        assert!(out.issues.is_empty(), "{:?}", out.issues);

        write(
            &fx.helper_dir,
            "docs/superpowers/specs/first.md",
            "# first\n",
        );
        fx.sync_helper();
        fx.sync_main();
        assert!(fx
            .main_dir
            .join("docs/superpowers/specs/first.md")
            .is_file());
    }

    // ----- review round: guards, classifier, throttles ------------------------------

    fn block_pushes_to(fx: &TwoInstalls, refname: &str) -> PathBuf {
        let hook = fx.origin.join("hooks/update");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"{}\" ]; then\n  echo \"error: GH006: Protected branch update failed for $1\" >&2\n  exit 1\nfi\nexit 0\n",
                refname
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        hook
    }

    #[test]
    fn net_slot_throttles_each_kind_and_repo_separately() {
        let dir = tempfile::TempDir::new().unwrap();
        let long = Duration::from_secs(3600);
        assert!(net_slot(NetKind::Fetch, 1, dir.path(), long));
        assert!(!net_slot(NetKind::Fetch, 1, dir.path(), long));
        // another kind, another repo, and a zero interval are independent
        assert!(net_slot(NetKind::Push, 1, dir.path(), long));
        assert!(net_slot(NetKind::Fetch, 2, dir.path(), long));
        assert!(net_slot(NetKind::Fetch, 1, dir.path(), Duration::ZERO));
    }

    #[test]
    fn a_recurring_issue_is_reported_once_until_it_changes() {
        let dir = tempfile::TempDir::new().unwrap();
        let issue = |d: &str| SyncIssue::new(Code::AutocommitFailed, "api").detail(d);
        assert_eq!(fresh_issues(7, dir.path(), vec![issue("boom")]).len(), 1);
        assert!(fresh_issues(7, dir.path(), vec![issue("boom")]).is_empty());
        // a different detail is a new problem
        assert_eq!(fresh_issues(7, dir.path(), vec![issue("other")]).len(), 1);
        // it went away and came back: reported again
        assert!(fresh_issues(7, dir.path(), vec![]).is_empty());
        assert_eq!(fresh_issues(7, dir.path(), vec![issue("other")]).len(), 1);
    }

    #[test]
    fn rule_delivery_retries_history_progress_independently_of_report_deduplication() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = AppDb::new(":memory:".into()).unwrap();
        let repo = db
            .upsert_repository("owner/history", None, None, None, None, None)
            .unwrap();
        let repo = db.get_repository(db.bump_repo_id(repo.id)).unwrap();
        let finish = |reason: Option<&str>, committed| {
            let mut pass = new_pass(&repo, dir.path(), "owner");
            pass.halt = true;
            pass.committed = committed;
            if let Some(reason) = reason {
                report_clock_diags(&mut pass, vec![reason.into()]);
            }
            let mut sync = SharedSync::empty();
            sync.passes.push(pass);
            sync.finish(&db, None)
        };

        let pending = "docs/todo.md: shared edit history pending; checked 200 of 526 commits";
        let first = finish(Some(pending), false);
        assert!(first.retry_rule_delivery);
        assert_eq!(first.issues[0].code, Code::SharedChronologyDeferred);
        let repeated = finish(Some(pending), false);
        assert!(repeated.issues.is_empty());
        assert!(repeated.retry_rule_delivery);
        assert!(finish(None, true).retry_rule_delivery);
        assert!(!finish(Some("docs/todo.md: invalid journal"), false).retry_rule_delivery);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn head_history_lookups_for_plumbing() {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        write(d, "f.md", "v1\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "one"]);
        let v1 = g(d, &["rev-parse", "HEAD:f.md"]);
        write(d, "f.md", "v2\n");
        g(d, &["commit", "-q", "-am", "two"]);
        let v2 = g(d, &["rev-parse", "HEAD:f.md"]);
        let git = gb();
        // present: HEAD's own copy
        assert_eq!(last_version_sha(&git, d, "HEAD", "f.md"), Some(v2.clone()));
        assert!(blobs_in_history(&git, d, "HEAD", "f.md").contains(&v1));
        assert!(blobs_in_history(&git, d, "HEAD", "f.md").contains(&v2));
        // deleted: the version before the deleting commit
        g(d, &["rm", "-q", "f.md"]);
        g(d, &["commit", "-q", "-m", "gone"]);
        assert_eq!(last_version_sha(&git, d, "HEAD", "f.md"), Some(v2));
        assert!(blobs_in_history(&git, d, "HEAD", "f.md").contains(&v1));
        // a blob this history never held, and a file it never had
        let foreign = "1".repeat(40);
        assert!(!blobs_in_history(&git, d, "HEAD", "f.md").contains(&foreign));
        assert_eq!(last_version_sha(&git, d, "HEAD", "never.md"), None);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_repo_in_the_middle_of_a_merge_or_detached_is_left_alone() {
        let fx = two_installs();
        fx.make_participant();
        let dev_before = fx.remote_rev("dev").unwrap();
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        let head = g(&fx.helper_dir, &["rev-parse", "HEAD"]);
        let merge_head = fx.helper_dir.join(".git/MERGE_HEAD");
        fs::write(&merge_head, format!("{}\n", head)).unwrap();
        let out = fx.sync_helper();
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(out.committed.is_empty());
        assert_eq!(fx.remote_rev("dev").unwrap(), dev_before);
        assert_eq!(g(&fx.helper_dir, &["rev-parse", "HEAD"]), head);
        assert_eq!(fx.helper_status(), None);

        fs::remove_file(&merge_head).unwrap();
        g(&fx.helper_dir, &["checkout", "-q", "--detach"]);
        let out = fx.sync_helper();
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert_eq!(fx.remote_rev("dev").unwrap(), dev_before);

        g(&fx.helper_dir, &["checkout", "-q", "helper-dev"]);
        assert_eq!(fx.sync_helper().committed, vec!["api".to_string()]);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn the_old_autocommit_never_touches_a_repo_the_shared_pass_took_over() {
        let fx = two_installs();
        fx.enable_main();
        // In the middle of a merge the shared pass leaves the repo alone; the
        // ordinary auto-commit would try a partial commit there and fail.
        let head = g(&fx.main_dir, &["rev-parse", "HEAD"]);
        fs::write(fx.main_dir.join(".git/MERGE_HEAD"), format!("{}\n", head)).unwrap();
        write(&fx.main_dir, "docs/server-api/api.md", "# API\n");
        let home = tempfile::TempDir::new().unwrap();
        let res = crate::sync::run_project_sync_in(
            &fx.main_db,
            fx.project_id,
            Some(home.path().to_path_buf()),
        )
        .unwrap();
        assert!(
            !res.errors.iter().any(|i| i.code == Code::AutocommitFailed),
            "{:?}",
            res.errors
        );
        assert!(res.committed.is_empty());
        assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), head);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn non_sync_commits_on_a_non_current_branch_block_plumbing_and_push() {
        let fx = two_installs();
        fx.make_participant();
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        fx.sync_helper(); // creates the local dev with our commit and pushes it
                          // The user commits code on the local `dev`, then goes back to its own branch.
        g(&fx.helper_dir, &["checkout", "-q", "dev"]);
        write(&fx.helper_dir, "src.rs", "fn main() {}\n");
        g(&fx.helper_dir, &["add", "src.rs"]);
        g(&fx.helper_dir, &["commit", "-q", "-m", "my code"]);
        g(&fx.helper_dir, &["checkout", "-q", "helper-dev"]);
        let local_dev = g(&fx.helper_dir, &["rev-parse", "dev"]);
        let remote_dev = fx.remote_rev("dev").unwrap();

        write(
            &fx.helper_dir,
            "docs/todo.md",
            &todo(&["T-500000", "T-500001"]),
        );
        let out = fx.sync_helper();
        assert_eq!(
            fx.remote_rev("dev^").unwrap(),
            remote_dev,
            "only the shared changes were published"
        );
        assert_eq!(
            g(&fx.helper_dir, &["rev-parse", "dev"]),
            local_dev,
            "never plumbed"
        );
        assert_eq!(fx.remote_file("dev", "src.rs"), None);
        assert_eq!(fx.helper_status(), None, "{:?}", out.issues);
        assert!(fx
            .remote_file("dev", "docs/todo.md")
            .unwrap()
            .contains("T-500001"));
        // The own branch still went through.
        assert!(fx
            .remote_file("helper-dev", "docs/todo.md")
            .unwrap()
            .contains("T-500001"));
    }

    /// T-000248 (D5): a two-parent merge on a NON-current branch is never
    /// "our linear commit" — not reset, not plumbed, not pushed — even when
    /// it carries the `SDH-Participant:` trailer a sync merge writes. Back on
    /// the branch, the next sync converges it normally (local ahead → push).
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_merge_commit_on_a_non_current_branch_is_never_reset() {
        let fx = two_installs();
        fx.make_participant();
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        fx.sync_helper();
        // A user merge on the non-current `dev`, trailer and all.
        g(&fx.helper_dir, &["checkout", "-q", "dev"]);
        write(&fx.helper_dir, "src.rs", "fn main() {}\n");
        g(&fx.helper_dir, &["add", "src.rs"]);
        g(&fx.helper_dir, &["commit", "-q", "-m", "my code"]);
        // A foreign commit lands on origin/dev — by hand, since the helper's
        // plumb above made main's own dev non-fast-forwardable.
        write(&fx.main_dir, "docs/server-api/api.md", "# API\n");
        g(&fx.main_dir, &["add", "docs/server-api/api.md"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "api doc"]);
        g(&fx.main_dir, &["fetch", "-q", "origin"]);
        g(&fx.main_dir, &["merge", "-q", "--no-edit", "origin/dev"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        g(&fx.helper_dir, &["fetch", "-q", "origin"]);
        g(
            &fx.helper_dir,
            &[
                "merge",
                "-q",
                "-m",
                "merge origin/dev\n\nSDH-Participant: helper",
                "origin/dev",
            ],
        );
        g(&fx.helper_dir, &["checkout", "-q", "helper-dev"]);
        let merged = g(&fx.helper_dir, &["rev-parse", "dev"]);
        assert_eq!(
            g(&fx.helper_dir, &["rev-list", "--parents", "-n1", "dev"])
                .split_whitespace()
                .count(),
            3,
            "a real merge commit on dev"
        );
        let remote_dev = fx.remote_rev("dev").unwrap();
        // The judgement refuses the two-parent tip, trailer or not.
        assert_eq!(
            local_tip_if_ours(&gb(), &fx.helper_dir, "dev").unwrap(),
            None
        );

        write(
            &fx.helper_dir,
            "docs/todo.md",
            &todo(&["T-500000", "T-500001"]),
        );
        fx.sync_helper();
        assert_eq!(
            g(&fx.helper_dir, &["rev-parse", "dev"]),
            merged,
            "never reset"
        );
        assert_eq!(
            fx.remote_rev("dev^").unwrap(),
            remote_dev,
            "the private merge was not pushed"
        );
        assert_eq!(fx.remote_file("dev", "src.rs"), None);
        assert_eq!(fx.helper_status(), None);
        assert!(fx
            .remote_file("helper-dev", "docs/todo.md")
            .unwrap()
            .contains("T-500001"));

        // Back on the branch the sync publishes the shared state as a
        // detached commit on the remote tip. The user's merge itself
        // never rides a sync push — only the shared paths do (T-000256).
        g(&fx.helper_dir, &["checkout", "-q", "dev"]);
        fx.sync_helper();
        assert_eq!(fx.helper_status(), None);
        assert!(
            git_sync::is_ancestor(&gb(), &fx.helper_dir, &merged, "dev").unwrap(),
            "private history is preserved"
        );
        assert_eq!(
            fx.remote_file("dev", "src.rs"),
            None,
            "private work in the merge never rides a sync push"
        );
        // Whatever was published sits on a shared-only commit whose parent
        // is the old remote tip — not the user's merge.
        let tip = fx.remote_rev("dev").unwrap();
        assert_ne!(tip, merged);
        if tip != remote_dev {
            assert_eq!(
                fx.remote_rev("dev^").as_deref(),
                Some(remote_dev.as_str()),
                "the published commit builds on the remote tip, not the merge"
            );
        }
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_diverged_branch_holding_only_our_commits_keeps_both_histories() {
        let fx = two_installs();
        fx.make_participant();
        let hook = block_pushes_to(&fx, "refs/heads/dev");
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        fx.sync_helper(); // local dev gets our commit; the push of dev is refused
        assert_eq!(fx.helper_status().as_deref(), Some("push_rejected"));
        fs::remove_file(&hook).unwrap();
        // Meanwhile the owner moves origin/dev.
        write(&fx.main_dir, "docs/server-api/api.md", "# API\n");
        fx.sync_main();
        assert!(fx.remote_file("dev", "docs/server-api/api.md").is_some());
        let old_local = g(&fx.helper_dir, &["rev-parse", "dev"]);
        let old_remote = fx.remote_rev("dev").unwrap();

        let out = fx.sync_helper();
        assert!(git_sync::is_ancestor(&gb(), &fx.origin, &old_local, "dev").unwrap());
        assert!(git_sync::is_ancestor(&gb(), &fx.origin, &old_remote, "dev").unwrap());
        assert!(fx
            .remote_file("dev", "docs/todo.md")
            .unwrap()
            .contains("T-500000"));
        assert!(fx.remote_file("dev", "docs/server-api/api.md").is_some());
        assert_eq!(fx.helper_status(), None, "{:?}", out.issues);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_newer_foreign_version_is_not_clobbered_by_plumbing() {
        let fx = two_installs();
        fx.make_participant();
        let req = "docs/server-requirements/x/REQ-001.md";
        write(&fx.helper_dir, req, "theirs\n");
        fx.sync_helper(); // helper-dev and dev now hold the helper's version
        write(&fx.main_dir, req, "mine\n");
        fx.sync_main();
        assert_eq!(
            fx.remote_file("helper-dev", req).as_deref(),
            Some("theirs\n"),
            "the helper's branch keeps a version this checkout never had"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn managed_root_files_are_committed_on_the_current_branch_only() {
        let fx = two_installs();
        fx.make_participant();
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        fx.sync_helper(); // helper-dev exists on origin now
        fx.sync_main(); // main creates its local copy of helper-dev
        write(&fx.main_dir, ".gitignore", "target\n");
        fx.sync_main();
        assert_eq!(
            fx.remote_file("dev", ".gitignore").as_deref(),
            Some("target\n")
        );
        assert_eq!(fx.remote_file("helper-dev", ".gitignore"), None);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn owner_off_the_dev_branch_still_sees_and_prunes_join_requests() {
        let fx = two_installs();
        fx.enable_main();
        g(&fx.main_dir, &["checkout", "-q", "-b", "feature"]);
        fx.sync_helper(); // pending: the request lands in origin/dev
        fx.sync_main(); // fetch; the owner is on `feature`
        assert!(!fx.main_dir.join(".sdh/requests/helper.json").exists());
        let reqs = list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo).unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].login, "helper");

        let s = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
        assert_eq!(s.structure.participants[0].band_start, 500_000);
        fx.sync_main();
        assert!(fx
            .remote_file("dev", ".sdh/project.json")
            .unwrap()
            .contains("\"helper\""));
        assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
        assert_eq!(g(&fx.main_dir, &["branch", "--show-current"]), "feature");
    }

    #[test]
    fn owner_on_clean_dev_behind_a_published_join_request_can_see_and_approve_it() {
        let fx = two_installs();
        fx.enable_main();
        fx.sync_helper();
        g(&fx.main_dir, &["fetch", "--quiet", "origin"]);
        assert_eq!(g(&fx.main_dir, &["branch", "--show-current"]), "dev");
        assert!(g(
            &fx.main_dir,
            &["status", "--porcelain", "--untracked-files=no"]
        )
        .is_empty());
        let requested_tip = g(&fx.main_dir, &["rev-parse", "origin/dev"]);
        assert_ne!(g(&fx.main_dir, &["rev-parse", "HEAD"]), requested_tip);
        let path = ".sdh/requests/helper.json";
        assert!(!fx.main_dir.join(path).exists());
        assert!(fx.remote_file("dev", path).is_some());
        let requests = || list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo).unwrap();
        let pending = requests();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].login, "helper");
        assert_eq!(pending[0].branch, "helper-dev");

        let approval =
            approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
        assert!(approval.published, "{:?}", approval.note);
        assert!(fx.remote_file("dev", path).is_none());
        assert!(requests().is_empty());

        g(&fx.main_dir, &["checkout", "--detach", &requested_tip]);
        assert!(fx.main_dir.join(path).exists());
        assert!(requests().is_empty());
    }

    // ----- project scope and probes ---------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn phase_a_only_reaches_the_shared_repos_of_the_synced_project() {
        let fx = two_installs();
        fx.enable_main();
        let other = fx
            .main_db
            .create_project("Other", None, "standard")
            .unwrap();
        let none = run_phase_a(&fx.main_db, Some(&gb()), Some(other.id));
        assert!(none.handled.is_empty());
        let some = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
        assert!(some.handled.contains(&fx.main_repo));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_role_less_repo_is_probed_at_most_every_ten_minutes_across_restarts() {
        let fx = two_installs();
        fx.enable_main();
        let mut imp = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
        imp.last_probe_unix = Some(unix_now());
        ss::write_shared_import(&fx.helper_db, fx.helper_repo, &imp).unwrap();
        fx.sync_helper();
        assert_eq!(
            fx.helper_db
                .get_shared_state(fx.helper_repo)
                .unwrap()
                .shared_role,
            None,
            "probed a minute ago: not looked at again"
        );
        assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);

        imp.last_probe_unix = Some(unix_now() - 700);
        ss::write_shared_import(&fx.helper_db, fx.helper_repo, &imp).unwrap();
        fx.sync_helper();
        assert_eq!(
            fx.helper_db
                .get_shared_state(fx.helper_repo)
                .unwrap()
                .shared_role
                .as_deref(),
            Some("pending")
        );
        assert!(fx.remote_file("dev", ".sdh/requests/helper.json").is_some());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_manual_probe_ignores_the_ten_minute_throttle() {
        let fx = two_installs();
        fx.enable_main();
        let mut imp = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
        imp.last_probe_unix = Some(unix_now());
        ss::write_shared_import(&fx.helper_db, fx.helper_repo, &imp).unwrap();
        let sync = probe_role_less(&fx.helper_db, Some(&gb()));
        assert!(
            sync.handled.contains(&fx.helper_repo),
            "probed a minute ago, but the user pressed the button"
        );
        assert_eq!(
            fx.helper_db
                .get_shared_state(fx.helper_repo)
                .unwrap()
                .shared_role
                .as_deref(),
            Some("pending")
        );
    }

    // ----- switching off, review round -------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn disable_before_any_sync_just_removes_the_files() {
        let fx = two_installs();
        enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap();
        assert!(fx.main_dir.join(".sdh/project.json").exists());
        let head = g(&fx.main_dir, &["rev-parse", "HEAD"]);
        let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(!res.pushed);
        assert!(!fx.main_dir.join(".sdh").exists());
        assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), head);
        let st = fx.main_db.get_shared_state(fx.main_repo).unwrap();
        assert!(!st.shared_mode && st.shared_role.is_none());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn only_the_owner_can_disable_and_nothing_flips_on_a_refusal() {
        let fx = two_installs();
        fx.make_participant();
        assert!(disable_shared_mode(&fx.helper_db, &gb(), fx.helper_repo).is_err());
        let st = fx.helper_db.get_shared_state(fx.helper_repo).unwrap();
        assert_eq!(st.shared_role.as_deref(), Some("contributor"));
        // the owner without the switch on is refused as well
        fx.main_db.set_shared_mode(fx.main_repo, false).unwrap();
        assert!(disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).is_err());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_refused_push_of_the_removal_is_retried_by_the_next_sync() {
        let fx = two_installs();
        fx.enable_main();
        let hook = block_pushes_to(&fx, "refs/heads/dev");
        let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(!res.pushed, "{:?}", res);
        assert!(
            !fx.main_db
                .get_shared_state(fx.main_repo)
                .unwrap()
                .shared_mode
        );
        assert_eq!(fx.main_status().as_deref(), Some("push_failed"));
        assert_eq!(
            ss::read_shared_import(&fx.main_db, fx.main_repo)
                .disabling
                .as_deref(),
            Some("dev")
        );
        assert!(fx.remote_file("dev", ".sdh/project.json").is_some());

        fs::remove_file(&hook).unwrap();
        fx.sync_main();
        assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
        assert_eq!(fx.main_status(), None);
        assert_eq!(
            ss::read_shared_import(&fx.main_db, fx.main_repo).disabling,
            None
        );
    }

    // ----- BUG-3: switching sharing off, branch clean-up and its failure paths ----------

    /// The helper is a contributor whose own branch `helper-dev` is on the remote
    /// and tracks `.sdh/project.json` (the owner plumbed it there), checked out in
    /// the helper's tree.
    fn helper_branch_with_sdh(fx: &TwoInstalls) {
        fx.make_participant();
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        fx.sync_helper(); // helper-dev and dev get the task
        fx.sync_main(); // the owner plumbs the structure into helper-dev
        fx.sync_helper(); // and the helper fast-forwards onto it
        assert!(fx.remote_file("helper-dev", ".sdh/project.json").is_some());
        assert!(fx.helper_dir.join(".sdh/project.json").exists());
    }

    /// The owner's switch-off as the remote sees it: `.sdh/` gone from dev only.
    fn owner_unshares_dev_only(fx: &TwoInstalls) {
        g(&fx.main_dir, &["rm", "-q", "-r", ".sdh"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "unshare"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    }

    fn tracks(dir: &Path, rev: &str) -> bool {
        !g(dir, &["ls-tree", "-r", "--name-only", rev, "--", ".sdh"]).is_empty()
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_failed_cleanup_push_is_retried_until_the_branch_on_origin_is_clean() {
        let fx = two_installs();
        helper_branch_with_sdh(&fx);
        owner_unshares_dev_only(&fx);
        let hook = block_pushes_to(&fx, "refs/heads/helper-dev");

        fx.sync_helper();
        // The role went at once; the clean-up is committed but did not reach origin.
        assert_eq!(shared_role_of(&fx), None);
        assert!(!tracks(&fx.helper_dir, "helper-dev"));
        assert!(!fx.helper_dir.join(".sdh/project.json").exists());
        assert!(fx.remote_file("helper-dev", ".sdh/project.json").is_some());
        assert!(
            ss::read_shared_import(&fx.helper_db, fx.helper_repo)
                .pinned_dev_branch
                .is_some(),
            "the pin stays until the clean-up has reached origin"
        );
        // Still pending on the next sync while the push keeps failing.
        fx.sync_helper();
        assert!(fx.remote_file("helper-dev", ".sdh/project.json").is_some());

        fs::remove_file(&hook).unwrap();
        fx.sync_helper();
        assert_eq!(fx.remote_file("helper-dev", ".sdh/project.json"), None);
        assert_eq!(shared_role_of(&fx), None);
        assert_eq!(
            ss::read_shared_import(&fx.helper_db, fx.helper_repo).pinned_dev_branch,
            None,
            "done: the pin is dropped"
        );
        // And it stays done.
        fx.sync_helper();
        assert_eq!(shared_role_of(&fx), None);
        assert!(!tracks(&fx.helper_dir, "helper-dev"));
    }

    fn shared_role_of(fx: &TwoInstalls) -> Option<String> {
        fx.helper_db
            .get_shared_state(fx.helper_repo)
            .unwrap()
            .shared_role
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn without_the_pinned_dev_ref_nothing_is_deleted() {
        let fx = two_installs();
        helper_branch_with_sdh(&fx);
        owner_unshares_dev_only(&fx);
        // The helper cannot reach the remote and has no copy of origin/dev: the
        // switch-off is not established, so nothing is taken for stale.
        g(
            &fx.helper_dir,
            &["update-ref", "-d", "refs/remotes/origin/dev"],
        );
        g(
            &fx.helper_dir,
            &["remote", "set-url", "origin", "/nonexistent/sdh-remote.git"],
        );
        fx.sync_helper();
        assert_eq!(shared_role_of(&fx).as_deref(), Some("contributor"));
        assert!(tracks(&fx.helper_dir, "helper-dev"));
        assert!(fx.helper_dir.join(".sdh/project.json").exists());
        assert!(ss::read_shared_import(&fx.helper_db, fx.helper_repo)
            .pinned_dev_branch
            .is_some());
    }

    /// A commit on top of `parent` with the same tree, made without touching any
    /// checkout.
    fn foreign_commit_on(dir: &Path, branch_ref: &str, parent: &str) {
        let tree = g(dir, &["rev-parse", &format!("{}^{{tree}}", parent)]);
        let c = g(dir, &["commit-tree", &tree, "-p", parent, "-m", "foreign"]);
        g(dir, &["update-ref", branch_ref, &c]);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_diverged_participant_branch_is_skipped_with_a_note() {
        let fx = two_installs();
        helper_branch_with_sdh(&fx);
        // The owner's local copy of helper-dev holds a commit origin does not have,
        // while the helper pushes another one after the owner's last fetch.
        foreign_commit_on(&fx.main_dir, "refs/heads/helper-dev", "origin/helper-dev");
        write(
            &fx.helper_dir,
            "docs/todo.md",
            &todo(&["T-500000", "T-500001"]),
        );
        fx.sync_helper();
        fx.sync_main(); // dev is up to date; helper-dev is diverged and left alone

        let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(res.pushed, "dev itself went through: {:?}", res);
        let note = res.note.unwrap_or_default();
        assert!(
            note.contains("helper-dev") && note.contains("diverged"),
            "{}",
            note
        );
        assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
        assert!(
            fx.remote_file("helper-dev", ".sdh/project.json").is_some(),
            "the diverged branch is left alone"
        );
        // The foreign commit was not pushed.
        assert!(!g(&fx.origin, &["log", "--format=%s", "helper-dev"])
            .lines()
            .any(|s| s == "foreign"));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_retried_removal_is_made_again_on_top_of_a_branch_origin_moved_past() {
        let fx = two_installs();
        helper_branch_with_sdh(&fx);
        let hook = block_pushes_to(&fx, "refs/heads/helper-dev");
        let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(!res.pushed, "{:?}", res);
        assert_eq!(fx.main_status().as_deref(), Some("push_failed"));
        let imp = ss::read_shared_import(&fx.main_db, fx.main_repo);
        assert_eq!(imp.disabling_branches, vec!["helper-dev".to_string()]);
        // dev already went through; helper-dev still tracks .sdh on origin.
        assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
        assert!(fx.remote_file("helper-dev", ".sdh/project.json").is_some());

        // The contributor pushes first: origin's helper-dev moves past the
        // owner's local copy (which holds the removal commit).
        fs::remove_file(&hook).unwrap();
        write(&fx.helper_dir, "extra.txt", "x\n");
        g(&fx.helper_dir, &["add", "extra.txt"]);
        g(&fx.helper_dir, &["commit", "-q", "-m", "extra"]);
        g(&fx.helper_dir, &["push", "-q", "origin", "helper-dev"]);

        fx.sync_main();
        assert_eq!(fx.remote_file("helper-dev", ".sdh/project.json"), None);
        assert_eq!(
            fx.remote_file("helper-dev", "extra.txt").as_deref(),
            Some("x\n"),
            "the contributor's commit is kept"
        );
        assert_eq!(fx.main_status(), None);
        let imp = ss::read_shared_import(&fx.main_db, fx.main_repo);
        assert_eq!(imp.disabling, None);
        assert!(imp.disabling_branches.is_empty());
    }

    // ----- T-000221: import of what arrived by commit ------------------------------

    use crate::models::{ActivityEvent, FileBugNote, TimelineFilter};

    fn note(id: &str, desc: &str, status: &str, attempts: i32) -> FileBugNote {
        FileBugNote {
            id: id.to_string(),
            date: "2026-10-01".to_string(),
            description: desc.to_string(),
            severity: "major".to_string(),
            category: "logic".to_string(),
            status: status.to_string(),
            fix_attempts: attempts,
            comment: None,
        }
    }

    fn bugs_md(notes: &[FileBugNote]) -> String {
        crate::export::generate_bug_reports(notes)
    }

    fn events(db: &AppDb, author: Option<&str>) -> Vec<ActivityEvent> {
        db.read_timeline_filtered(
            &TimelineFilter {
                start_date: "1970-01-01".into(),
                end_date: "2100-01-01".into(),
                event_kinds: None,
                project_ids: None,
                repo_ids: None,
                search: None,
                author: author.filter(|a| *a != "me").map(String::from),
                author_is_me: author == Some("me"),
            },
            0,
            1000,
        )
        .unwrap()
    }

    fn bug_events_of(db: &AppDb, display_id: &str) -> Vec<ActivityEvent> {
        events(db, None)
            .into_iter()
            .filter(|e| e.kind == "bug_event" && e.bug_display_id.as_deref() == Some(display_id))
            .collect()
    }

    fn task_events_of(db: &AppDb, task_id: &str) -> Vec<ActivityEvent> {
        events(db, None)
            .into_iter()
            .filter(|e| e.kind == "task_event" && e.task_display_id.as_deref() == Some(task_id))
            .collect()
    }

    /// An owner DB bug, with its `created` event, and the MD regenerated.
    fn owner_bug(fx: &TwoInstalls, nid: i64, desc: &str, status: &str, attempts: i32) {
        let bug = fx
            .main_db
            .insert_bug(
                fx.main_repo,
                nid,
                "2026-10-01T00:00:00Z",
                desc,
                "major",
                "logic",
                status,
                attempts,
                None,
                (status == "confirmed").then_some("2026-10-02T00:00:00Z"),
            )
            .unwrap();
        fx.main_db
            .insert_bug_event(bug.id, "created", None, Some("created"), &bug.created_at)
            .unwrap();
        for _ in 0..attempts {
            fx.main_db
                .insert_bug_event(
                    bug.id,
                    "entered_testing",
                    Some("in-progress"),
                    Some("testing"),
                    "2026-10-01T10:00:00Z",
                )
                .unwrap();
        }
    }

    fn entered_testing(db: &AppDb, display_id: &str) -> usize {
        bug_events_of(db, display_id)
            .iter()
            .filter(|e| e.event_type == "entered_testing")
            .count()
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_bug_the_helper_committed_arrives_with_its_author_and_events() {
        let fx = two_installs();
        fx.make_participant();
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        let mut b = note("B-500000", "found by helper", "testing", 2);
        b.comment = Some("see logs".into());
        write(&fx.helper_dir, "docs/bug-reports.md", &bugs_md(&[b]));
        fx.sync_helper();

        fx.sync_main();
        let got = fx
            .main_db
            .get_bug_by_display_id(fx.main_repo, "B-500000")
            .unwrap()
            .expect("the helper's bug is in the owner's database");
        assert_eq!(got.numeric_id, 500000);
        assert_eq!(got.description, "found by helper");
        assert_eq!(got.status, "testing");
        assert_eq!(got.fix_attempts, 2);
        assert_eq!(got.comment.as_deref(), Some("see logs"));
        assert!(got.created_at.starts_with("2026-10-01"));

        let evs = bug_events_of(&fx.main_db, "B-500000");
        assert!(evs.iter().any(|e| e.event_type == "created"));
        assert_eq!(
            entered_testing(&fx.main_db, "B-500000"),
            got.fix_attempts as usize,
            "COUNT(entered_testing) == fix_attempts"
        );
        // No trailer range on the first import: the band owner is the author.
        assert!(evs.iter().all(|e| e.author.as_deref() == Some("helper")));
        // The work tree still holds the row (the reconcile did not drop it).
        assert!(fs::read_to_string(fx.main_dir.join("docs/bug-reports.md"))
            .unwrap()
            .contains("B-500000"));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_committed_protected_change_is_accepted_and_attributed_by_trailer() {
        let fx = two_installs();
        fx.make_participant();
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        owner_bug(&fx, 1, "original text", "created", 0);
        crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
        fx.sync_main(); // committed + pushed: its own content, nothing to import
        let imp = ss::read_shared_import(&fx.main_db, fx.main_repo);
        assert!(
            imp.blobs.contains_key("docs/bug-reports.md"),
            "the own commit is recorded: {:?}",
            imp
        );
        fx.sync_helper(); // the helper receives the file

        let text = fs::read_to_string(fx.helper_dir.join("docs/bug-reports.md")).unwrap();
        assert!(text.contains("original text"));
        // The helper's UI changes a protected field and the status; the sync
        // commits the rendering.
        let hb = fx
            .helper_db
            .get_bug_by_display_id(fx.helper_repo, "B-000001")
            .unwrap()
            .expect("migrated from the file that arrived");
        fx.helper_db
            .update_bug_fields(hb.id, Some("helper rewrote it"), None, None, None)
            .unwrap();
        fx.helper_db
            .update_bug_status(hb.id, "in-progress", None, None)
            .unwrap();
        crate::sync::bugs::regenerate_bugs_md(&fx.helper_db, fx.helper_repo).unwrap();
        fx.sync_helper();

        fx.sync_main();
        let got = fx
            .main_db
            .get_bug_by_display_id(fx.main_repo, "B-000001")
            .unwrap()
            .unwrap();
        assert_eq!(got.description, "helper rewrote it");
        assert_eq!(got.status, "in-progress");
        let evs = bug_events_of(&fx.main_db, "B-000001");
        let taken = evs.iter().find(|e| e.event_type == "taken").unwrap();
        // B-000001 lies in main's band, so only the trailer can name the helper.
        assert_eq!(taken.author.as_deref(), Some("helper"));
        let created = evs.iter().find(|e| e.event_type == "created").unwrap();
        assert_eq!(created.author, None);
        // The rendering sticks.
        assert!(fs::read_to_string(fx.main_dir.join("docs/bug-reports.md"))
            .unwrap()
            .contains("helper rewrote it"));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_uncommitted_local_edit_of_a_protected_field_is_restored() {
        let fx = two_installs();
        fx.make_participant();
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        owner_bug(&fx, 1, "original text", "created", 0);
        crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
        fx.sync_main();

        let path = fx.main_dir.join("docs/bug-reports.md");
        let edited = fs::read_to_string(&path)
            .unwrap()
            .replace("original text", "local AI changed it");
        fs::write(&path, edited).unwrap();
        fx.sync_main();

        let got = fx
            .main_db
            .get_bug_by_display_id(fx.main_repo, "B-000001")
            .unwrap()
            .unwrap();
        assert_eq!(got.description, "original text");
        assert!(fs::read_to_string(&path).unwrap().contains("original text"));
        assert!(!fs::read_to_string(&path)
            .unwrap()
            .contains("local AI changed it"));
    }

    /// T-000268: the fleet-deletion convergence for bugs. The helper
    /// hard-deletes the bug through the UI path (DB delete + regen) — the only
    /// channel that can birth a tombstone, because reconcile has nothing left
    /// to restore — the auto-commit stamps it, the owner merges the file
    /// without the row, and reconcile reads the tombstone: the DB row follows
    /// the deletion instead of being resurrected into an endless ping-pong.
    #[ignore = "spawns git: very slow on Windows (7 full sync passes); run with --include-ignored (CI does)"]
    #[test]
    fn a_fleet_deleted_bug_leaves_every_database_and_stays_dead() {
        let fx = two_installs();
        fx.make_participant_via_syncs();
        for login in ["owner", "helper"] {
            write(
                &fx.main_dir,
                &format!(".sdh/app-versions/{}.json", login),
                "{\"app_version\":\"1.25.0\"}\n",
            );
        }
        g(&fx.main_dir, &["add", ".sdh/app-versions"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "versions"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo).unwrap();
        fx.sync_helper();
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        owner_bug(&fx, 1, "doomed row", "created", 0);
        crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
        fx.sync_main();
        fx.sync_helper();

        // The helper holds the row in its own database — the fixture premise.
        let hb = fx
            .helper_db
            .get_bug_by_display_id(fx.helper_repo, "B-000001")
            .unwrap()
            .expect("the helper migrated the arriving row");

        // The UI delete path: DB row gone, the regen drops the line.
        fx.helper_db.delete_bug(hb.id).unwrap();
        crate::sync::bugs::regenerate_bugs_md(&fx.helper_db, fx.helper_repo).unwrap();
        fx.sync_helper();

        // Premise check: the tombstone rode the helper's commit.
        let ledger_text = fs::read_to_string(
            fx.helper_dir
                .join(".sdh/edit-clocks/docs--bug-reports.md.json"),
        )
        .expect("the ledger exists post-activation");
        assert!(
            ledger_text.contains("r:B-000001"),
            "the deletion stamped the row key: {}",
            ledger_text
        );

        // The owner merges: the file arrives without the row, the unioned
        // ledger carries the tombstone — reconcile must delete, not restore.
        fx.sync_main();
        assert!(
            fx.main_db
                .get_bug_by_display_id(fx.main_repo, "B-000001")
                .unwrap()
                .is_none(),
            "the owner DB row follows the fleet deletion"
        );
        assert!(
            !fs::read_to_string(fx.main_dir.join("docs/bug-reports.md"))
                .unwrap()
                .contains("B-000001"),
            "the render must not resurrect the tombstoned row"
        );

        // Convergence: a full round settles whatever the propagation carried,
        // then the fleet must fall silent — no resurrection, no new commits.
        fx.sync_helper();
        fx.sync_main();
        let count = |dir: &Path, rev: &str| -> String { g(dir, &["rev-list", "--count", rev]) };
        let before = count(&fx.main_dir, "dev");
        fx.sync_main();
        fx.sync_helper();
        fx.sync_main();
        assert!(
            fx.main_db
                .get_bug_by_display_id(fx.main_repo, "B-000001")
                .unwrap()
                .is_none(),
            "the row stays dead"
        );
        assert!(
            !fs::read_to_string(fx.helper_dir.join("docs/bug-reports.md"))
                .unwrap()
                .contains("B-000001"),
            "the helper copy stays clean"
        );
        assert_eq!(before, count(&fx.main_dir, "dev"), "converged means silent");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_row_only_the_work_tree_has_is_not_a_bug() {
        let fx = two_installs();
        fx.make_participant();
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        owner_bug(&fx, 1, "real one", "created", 0);
        crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
        fx.sync_main();
        let path = fx.main_dir.join("docs/bug-reports.md");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("- B-000009 | 2026-10-05 | invented by AI | major | logic | created | 0 |\n");
        fs::write(&path, text).unwrap();
        fx.sync_main();
        assert!(fx
            .main_db
            .get_bug_by_display_id(fx.main_repo, "B-000009")
            .unwrap()
            .is_none());
        assert!(!fs::read_to_string(&path).unwrap().contains("B-000009"));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_confirmed_bug_removed_by_commit_is_archived_a_live_one_is_kept() {
        let fx = two_installs();
        fx.make_participant();
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        // helper-dev must exist on origin so that the owner plumbs into it.
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        fx.sync_helper();
        fx.sync_main();
        owner_bug(&fx, 1, "verdict given", "confirmed", 1);
        owner_bug(&fx, 2, "still open", "testing", 1);
        crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
        fx.sync_main(); // committed to dev and plumbed into helper-dev
        fx.sync_helper(); // the helper receives the file

        // The helper's local AI deletes both rows. The live one is restored, the
        // confirmed one is acknowledged; the sync commits and plumbs that into
        // origin's dev, which still holds both rows from the owner.
        write(&fx.helper_dir, "docs/bug-reports.md", &bugs_md(&[]));
        fx.sync_helper();
        assert!(!fx
            .remote_file("dev", "docs/bug-reports.md")
            .unwrap()
            .contains("B-000001"));

        fx.sync_main();
        let confirmed = fx
            .main_db
            .get_bug_by_display_id(fx.main_repo, "B-000001")
            .unwrap()
            .unwrap();
        assert!(confirmed.archived_from_md_at.is_some(), "acknowledged");
        let live = fx
            .main_db
            .get_bug_by_display_id(fx.main_repo, "B-000002")
            .unwrap()
            .unwrap();
        assert_eq!(live.status, "testing");
        assert_eq!(live.archived_from_md_at, None);
        let rendered = fs::read_to_string(fx.main_dir.join("docs/bug-reports.md")).unwrap();
        assert!(rendered.contains("B-000002"), "re-rendered:\n{}", rendered);
        assert!(!rendered.contains("B-000001"));
        // The deletion stays deleted on both branches after the next rounds.
        fx.sync_main();
        fx.sync_helper();
        for branch in ["dev", "helper-dev"] {
            let t = fx.remote_file(branch, "docs/bug-reports.md").unwrap();
            assert!(!t.contains("B-000001"), "{} resurrected it:\n{}", branch, t);
            assert!(
                t.contains("B-000002"),
                "{} lost the live bug:\n{}",
                branch,
                t
            );
        }
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn task_events_carry_the_author_of_the_commit_and_local_edits_carry_none() {
        let fx = two_installs();
        fx.make_participant();
        write(&fx.main_dir, "docs/todo.md", &todo(&["T-000001"]));
        crate::sync::tasks::sync_tasks_for_repo(&fx.main_db, fx.main_repo).unwrap();
        fx.sync_main(); // committed
        fx.sync_helper();

        let started = fs::read_to_string(fx.helper_dir.join("docs/todo.md"))
            .unwrap()
            .replace("| open |", "| in-progress |");
        write(&fx.helper_dir, "docs/todo.md", &started);
        fx.sync_helper();

        fx.sync_main(); // arrives
        let evs = task_events_of(&fx.main_db, "T-000001");
        let taken = evs.iter().find(|e| e.event_type == "taken").unwrap();
        assert_eq!(taken.author.as_deref(), Some("helper"));
        let before = evs.len();

        // The ordinary disk run after the import sees nothing new.
        crate::sync::tasks::sync_tasks_for_repo(&fx.main_db, fx.main_repo).unwrap();
        assert_eq!(task_events_of(&fx.main_db, "T-000001").len(), before);

        // A local edit made afterwards is this install's own.
        let reviewed = fs::read_to_string(fx.main_dir.join("docs/todo.md"))
            .unwrap()
            .replace("| in-progress |", "| review |");
        write(&fx.main_dir, "docs/todo.md", &reviewed);
        crate::sync::tasks::sync_tasks_for_repo(&fx.main_db, fx.main_repo).unwrap();
        let evs = task_events_of(&fx.main_db, "T-000001");
        let review = evs.iter().find(|e| e.event_type == "review").unwrap();
        assert_eq!(review.author, None);
        // And the author filter finds exactly the helper's events.
        let mine = events(&fx.main_db, Some("helper"));
        assert!(!mine.is_empty());
        assert!(mine.iter().all(|e| e.author.as_deref() == Some("helper")));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn the_first_sync_is_a_baseline_and_applies_nothing_spurious() {
        let fx = two_installs();
        fx.make_participant();
        // The owner commits a bug and a task.
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        owner_bug(&fx, 1, "shared bug", "testing", 1);
        crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
        write(&fx.main_dir, "docs/todo.md", &todo(&["T-000001"]));
        fx.sync_main();

        // The helper already has the same bug and the same (older) task in its
        // own database, and has never imported anything.
        let hb = fx
            .helper_db
            .insert_bug(
                fx.helper_repo,
                1,
                "2026-10-01T00:00:00Z",
                "shared bug",
                "major",
                "logic",
                "testing",
                1,
                None,
                None,
            )
            .unwrap();
        fx.helper_db
            .insert_bug_event(hb.id, "created", None, Some("created"), &hb.created_at)
            .unwrap();
        fx.helper_db
            .insert_bug_event(
                hb.id,
                "entered_testing",
                Some("in-progress"),
                Some("testing"),
                "2026-10-01T10:00:00Z",
            )
            .unwrap();
        fx.helper_db
            .set_bugs_migrated_at(fx.helper_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        fx.helper_db
            .insert_task(
                fx.helper_repo,
                "T-000001",
                "T",
                "task T-000001",
                Some(1.0),
                Some("low"),
                Some("in-progress"),
                Some("v1.0.0"),
                "todo",
                "2026-10-01",
            )
            .unwrap();
        fx.helper_db
            .mark_tasks_migrated(fx.helper_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        let bugs_before = bug_events_of(&fx.helper_db, "B-000001").len();
        let tasks_before = task_events_of(&fx.helper_db, "T-000001").len();

        fx.sync_helper();
        assert_eq!(bug_events_of(&fx.helper_db, "B-000001").len(), bugs_before);
        assert_eq!(
            fx.helper_db
                .get_bug_by_display_id(fx.helper_repo, "B-000001")
                .unwrap()
                .unwrap()
                .fix_attempts,
            1
        );
        // Tasks: the baseline leaves the mirror to the disk run.
        assert_eq!(
            task_events_of(&fx.helper_db, "T-000001").len(),
            tasks_before
        );
        let imp = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
        assert!(imp.blobs.contains_key("docs/todo.md"), "{:?}", imp);
        assert!(imp.blobs["docs/bug-reports.md"].contains('@'));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_file_that_does_not_change_is_not_imported_twice() {
        let fx = two_installs();
        fx.make_participant();
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        write(
            &fx.helper_dir,
            "docs/bug-reports.md",
            &bugs_md(&[note("B-500000", "once", "testing", 1)]),
        );
        fx.sync_helper();
        fx.sync_main();
        let n = bug_events_of(&fx.main_db, "B-500000").len();
        assert!(n >= 2);
        fx.sync_main();
        fx.sync_helper();
        fx.sync_main();
        assert_eq!(bug_events_of(&fx.main_db, "B-500000").len(), n);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn authors_follow_the_trailer_or_the_band() {
        let s = ProjectStructure {
            format: 1,
            project: ss::StructProject {
                name: "Acme".into(),
                project_type: "standard".into(),
            },
            main: ss::StructMain {
                login: "Owner".into(),
                dev_branch: "dev".into(),
            },
            repos: vec![],
            microservices: vec![],
            topology: None,
            participants: vec![
                ss::Participant {
                    login: "helper".into(),
                    branch: "h".into(),
                    band_start: 500000,
                },
                ss::Participant {
                    login: "other".into(),
                    branch: "o".into(),
                    band_start: 600000,
                },
            ],
        };
        let a = Authors {
            me: "Owner".into(),
            structure: Some(s),
        };
        // one foreign login
        let r = a.rule(Some(vec!["helper".into(), "Helper".into()]));
        assert_eq!(a.resolve(&r, Some(1)).as_deref(), Some("helper"));
        // this install's own login does not count towards "several"
        let r = a.rule(Some(vec!["Owner".into(), "helper".into(), "owner".into()]));
        assert_eq!(a.resolve(&r, Some(42)).as_deref(), Some("helper"));
        // only this install / nobody
        let r = a.rule(Some(vec!["owner".into()]));
        assert_eq!(a.resolve(&r, Some(500001)), None);
        let r = a.rule(Some(vec![]));
        assert_eq!(a.resolve(&r, Some(500001)), None);
        // several logins: per id band; main's own band is this install
        let r = a.rule(Some(vec!["helper".into(), "other".into()]));
        assert_eq!(a.resolve(&r, Some(500010)).as_deref(), Some("helper"));
        assert_eq!(a.resolve(&r, Some(600010)).as_deref(), Some("other"));
        assert_eq!(a.resolve(&r, Some(42)), None);
        // unusable range: same as several
        let r = a.rule(None);
        assert_eq!(a.resolve(&r, Some(600010)).as_deref(), Some("other"));
        assert_eq!(id_number("T-500001"), Some(500001));
        assert_eq!(id_number("B-000042"), Some(42));
        assert_eq!(id_number("nonsense"), None);
    }

    // ----- T-000220 review minors -----------------------------------------------

    fn commit_on(dir: &Path, branch: &str, msg: &str) -> String {
        let tree = g(dir, &["rev-parse", &format!("{}^{{tree}}", branch)]);
        let new = g(dir, &["commit-tree", &tree, "-p", branch, "-m", msg]);
        g(
            dir,
            &["update-ref", &format!("refs/heads/{}", branch), &new],
        );
        new
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn reset_to_origin_uses_the_judged_tip_and_refuses_a_checked_out_branch() {
        let fx = two_installs();
        let dir = &fx.main_dir;
        g(dir, &["branch", "side"]);
        g(dir, &["push", "-q", "origin", "side"]);
        let judged = g(dir, &["rev-parse", "side"]);
        let origin_side = judged.clone();
        // the branch moves after it was judged
        let moved = commit_on(dir, "side", "moved after the judgement");
        assert!(!reset_to_origin(&gb(), dir, "side", &judged).unwrap());
        assert_eq!(g(dir, &["rev-parse", "side"]), moved, "left alone");
        // the judged tip is the current one: reset, with a backup
        assert!(reset_to_origin(&gb(), dir, "side", &moved).unwrap());
        assert_eq!(g(dir, &["rev-parse", "side"]), origin_side);
        assert_eq!(g(dir, &["rev-parse", "refs/sdh-backup/side"]), moved);
        // a checked-out branch is refused outright
        let tip = g(dir, &["rev-parse", "dev"]);
        assert!(reset_to_origin(&gb(), dir, "dev", &tip).is_err());
        assert_eq!(g(dir, &["rev-parse", "dev"]), tip);
        // the judgement itself reports the sha it judged
        assert_eq!(
            local_tip_if_ours(&gb(), dir, "side").unwrap(),
            Some(origin_side)
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_pending_removal_is_fetched_before_it_is_pushed() {
        let fx = two_installs();
        fx.enable_main();
        let hook = block_pushes_to(&fx, "refs/heads/dev");
        disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert_eq!(fx.main_status().as_deref(), Some("push_failed"));
        fs::remove_file(&hook).unwrap();
        // The remote is unreachable now: the retry fails at the fetch.
        g(
            &fx.main_dir,
            &["remote", "set-url", "origin", "/nonexistent/origin.git"],
        );
        fx.sync_main();
        assert_eq!(fx.main_status().as_deref(), Some("fetch_failed"));
        assert_eq!(
            ss::read_shared_import(&fx.main_db, fx.main_repo)
                .disabling
                .as_deref(),
            Some("dev"),
            "still pending"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn enabling_sharing_again_drops_a_leftover_removal_marker() {
        let fx = two_installs();
        fx.enable_main();
        block_pushes_to(&fx, "refs/heads/dev");
        disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert_eq!(
            ss::read_shared_import(&fx.main_db, fx.main_repo)
                .disabling
                .as_deref(),
            Some("dev")
        );
        enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap();
        assert_eq!(
            ss::read_shared_import(&fx.main_db, fx.main_repo).disabling,
            None
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn last_common_blob_finds_the_shared_version_of_unrelated_lineages() {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        write(d, "f.md", "A\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "a"]);
        let a = g(d, &["rev-parse", "HEAD:f.md"]);
        write(d, "f.md", "C\n");
        g(d, &["commit", "-q", "-am", "c"]);
        // A second root that never shares a commit with `dev`, only the blob A.
        g(d, &["checkout", "-q", "--orphan", "other"]);
        g(d, &["rm", "-rfq", "."]);
        write(d, "f.md", "X\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "x"]);
        write(d, "f.md", "A\n");
        g(d, &["commit", "-q", "-am", "a again"]);
        write(d, "f.md", "B\n");
        g(d, &["commit", "-q", "-am", "b"]);
        let git = gb();
        assert_eq!(git_sync::merge_base(&git, d, "dev", "other").unwrap(), None);
        assert_eq!(
            last_common_blob(&git, d, "dev", "other", "f.md"),
            Some(a.clone())
        );
        assert_eq!(last_common_blob(&git, d, "other", "dev", "f.md"), Some(a));
        // Content recurs: the other side's tip equals an old version, but the
        // last state both held is the one in between.
        g(d, &["checkout", "-q", "dev"]);
        write(
            d, "r.md", "A
",
        );
        g(d, &["add", "r.md"]);
        g(d, &["commit", "-q", "-m", "r1"]);
        write(
            d, "r.md", "X
",
        );
        g(d, &["commit", "-q", "-am", "r2"]);
        let x = g(d, &["rev-parse", "HEAD:r.md"]);
        write(
            d, "r.md", "Z
",
        );
        g(d, &["commit", "-q", "-am", "r3"]);
        g(d, &["checkout", "-q", "other"]);
        write(
            d, "r.md", "A
",
        );
        g(d, &["add", "r.md"]);
        g(d, &["commit", "-q", "-m", "o1"]);
        write(
            d, "r.md", "X
",
        );
        g(d, &["commit", "-q", "-am", "o2"]);
        write(
            d, "r.md", "A
",
        );
        g(d, &["commit", "-q", "-am", "o3"]);
        assert_eq!(last_common_blob(&git, d, "dev", "other", "r.md"), Some(x));
        // nothing in common, and a file neither has
        write(d, "g.md", "only other\n");
        g(d, &["add", "g.md"]);
        g(d, &["commit", "-q", "-m", "g"]);
        assert_eq!(last_common_blob(&git, d, "dev", "other", "g.md"), None);
        assert_eq!(last_common_blob(&git, d, "dev", "other", "nope.md"), None);
    }

    /// Commit each version of `docs/todo.md` in turn on `branch`; an `orphan`
    /// branch shares no commit with the others, only blobs.
    fn commit_lineage(d: &Path, branch: &str, orphan: bool, versions: &[&str]) {
        if orphan {
            g(d, &["checkout", "-q", "--orphan", branch]);
            g(d, &["rm", "-rfq", "--ignore-unmatch", "."]);
        } else {
            g(d, &["checkout", "-q", "-B", branch]);
        }
        for (i, v) in versions.iter().enumerate() {
            if *v == "<binary>" {
                // A version that is not text.
                fs::create_dir_all(d.join("docs")).unwrap();
                fs::write(d.join("docs/todo.md"), [0xffu8, 0xfe, 0x00, 0x80]).unwrap();
            } else {
                write(d, "docs/todo.md", v);
            }
            g(d, &["add", "docs/todo.md"]);
            g(d, &["commit", "-q", "-m", &format!("{} {}", branch, i)]);
        }
    }

    /// `ours` is HEAD's history (the work tree is its tip), `theirs` the
    /// plumbed branch's; returns the todo.md the branch holds afterwards.
    fn plumb_lineages(ours: &[&str], theirs: &[&str]) -> String {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        commit_lineage(d, "other", true, theirs);
        commit_lineage(d, "dev", true, ours);
        let spec = vec!["docs/todo.md".to_string()];
        plumb_into_branch(&gb(), d, "other", &spec, "me", &[], &None, &mut Vec::new()).unwrap();
        g(d, &["show", "other:docs/todo.md"])
    }

    #[test]
    fn a_repeating_history_does_not_resurrect_a_row_we_deleted() {
        // S0 = both rows, K = T-000001 deleted. Our history ends one deletion
        // after the branch's tip: the branch is a prefix of ours, so it simply
        // missed the last deletion.
        let s0 = todo(&["T-000001", "T-000002"]);
        let k = todo(&["T-000002"]);
        let got = plumb_lineages(&[&s0, &k, &s0, &k], &[&s0, &k, &s0]);
        assert!(!got.contains("T-000001"), "resurrected:\n{}", got);
        assert!(got.contains("T-000002"));
    }

    // ----- T-000265/274: clock-ledger union plumbing -----------------------

    fn clock_fixture() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        write(d, "docs/todo.md", &todo(&["T-000001"]));
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "base"]);
        g(d, &["checkout", "-q", "-b", "other"]);
        write(d, "docs/todo.md", &todo(&["T-000002"]));
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "other"]);
        g(d, &["checkout", "-q", "dev"]);
        dir
    }

    fn ledger_json(pairs: &[(&str, &str, i64, bool)]) -> String {
        use crate::sync::edit_clocks::{ClockEntry, ClockLedger};
        let mut l = ClockLedger::new("docs/todo.md");
        for (k, h, t, del) in pairs {
            l.entries.insert(
                k.to_string(),
                ClockEntry {
                    h: h.to_string(),
                    t: *t,
                    src: format!("src-{}", t),
                    del: *del,
                },
            );
        }
        l.serialize().unwrap()
    }

    const CLOCK_REL: &str = ".sdh/edit-clocks/docs--todo.md.json";

    fn commit_clock(d: &Path, json: &str) {
        write(d, CLOCK_REL, json);
        g(d, &["add", CLOCK_REL]);
        g(d, &["commit", "-q", "-m", "clock"]);
    }

    fn branch_clock(d: &Path, branch: &str) -> String {
        g(d, &["show", &format!("{}:{}", branch, CLOCK_REL)])
    }

    fn plumb_clocks(d: &Path) -> Vec<String> {
        let spec = vec![".sdh/edit-clocks".to_string()];
        let mut diags = Vec::new();
        plumb_into_branch(&gb(), d, "other", &spec, "me", &[], &None, &mut diags).unwrap();
        diags
    }

    #[test]
    fn clock_ledgers_union_by_key_maximum_not_by_side() {
        let dir = clock_fixture();
        let d = dir.path();
        // Ours: A@100, B@200. Theirs: B@150 (staler), C@300.
        commit_clock(
            d,
            &ledger_json(&[("r:A", "ha", 100, false), ("r:B", "hb2", 200, false)]),
        );
        g(d, &["checkout", "-q", "other"]);
        commit_clock(
            d,
            &ledger_json(&[("r:B", "hb1", 150, false), ("r:C", "hc", 300, false)]),
        );
        g(d, &["checkout", "-q", "dev"]);
        plumb_clocks(d);
        let merged = branch_clock(d, "other");
        use crate::sync::edit_clocks::ClockLedger;
        let l = ClockLedger::parse(merged.as_bytes(), CLOCK_REL).unwrap();
        assert_eq!(l.entries.len(), 3, "{:?}", l.entries.keys());
        // The NEWER B wins even though it is ours — position never decides.
        assert_eq!(l.entries["r:B"].h, "hb2");
        assert_eq!(l.entries["r:B"].t, 200);
        assert_eq!(l.entries["r:A"].t, 100);
        assert_eq!(l.entries["r:C"].t, 300);
    }

    #[test]
    fn clock_union_is_commutative_across_machines() {
        // The same two ledgers plumbed in the opposite orientation must
        // produce the same bytes — the transport cannot be positional.
        let one = {
            let dir = clock_fixture();
            let d = dir.path();
            commit_clock(
                d,
                &ledger_json(&[("r:A", "ha", 100, false), ("r:B", "hb2", 200, false)]),
            );
            g(d, &["checkout", "-q", "other"]);
            commit_clock(
                d,
                &ledger_json(&[("r:B", "hb1", 150, false), ("r:C", "hc", 300, false)]),
            );
            g(d, &["checkout", "-q", "dev"]);
            plumb_clocks(d);
            branch_clock(d, "other")
        };
        let two = {
            let dir = clock_fixture();
            let d = dir.path();
            commit_clock(
                d,
                &ledger_json(&[("r:B", "hb1", 150, false), ("r:C", "hc", 300, false)]),
            );
            g(d, &["checkout", "-q", "other"]);
            commit_clock(
                d,
                &ledger_json(&[("r:A", "ha", 100, false), ("r:B", "hb2", 200, false)]),
            );
            g(d, &["checkout", "-q", "dev"]);
            plumb_clocks(d);
            branch_clock(d, "other")
        };
        assert_eq!(one, two);
    }

    #[test]
    fn a_branch_side_clock_we_lack_is_not_clobbered() {
        let dir = clock_fixture();
        let d = dir.path();
        // Only the branch holds a ledger; we have none — the union is the
        // branch's own content, so nothing is written.
        g(d, &["checkout", "-q", "other"]);
        commit_clock(d, &ledger_json(&[("r:C", "hc", 300, false)]));
        let before = g(d, &["rev-parse", "other"]);
        g(d, &["checkout", "-q", "dev"]);
        plumb_clocks(d);
        assert_eq!(g(d, &["rev-parse", "other"]), before, "no write expected");
    }

    #[test]
    fn our_clock_publishes_to_a_branch_without_one() {
        let dir = clock_fixture();
        let d = dir.path();
        commit_clock(d, &ledger_json(&[("r:A", "ha", 100, false)]));
        plumb_clocks(d);
        use crate::sync::edit_clocks::ClockLedger;
        let l = ClockLedger::parse(branch_clock(d, "other").as_bytes(), CLOCK_REL).unwrap();
        assert_eq!(l.entries["r:A"].t, 100);
    }

    #[test]
    fn a_corrupt_branch_clock_freezes_the_file() {
        let dir = clock_fixture();
        let d = dir.path();
        commit_clock(d, &ledger_json(&[("r:A", "ha", 100, false)]));
        g(d, &["checkout", "-q", "other"]);
        write(d, CLOCK_REL, "{not json");
        g(d, &["add", CLOCK_REL]);
        g(d, &["commit", "-q", "-m", "corrupt"]);
        let before = g(d, &["rev-parse", "other"]);
        g(d, &["checkout", "-q", "dev"]);
        let diags = plumb_clocks(d);
        assert_eq!(
            g(d, &["rev-parse", "other"]),
            before,
            "corruption must not propagate"
        );
        assert!(
            diags
                .iter()
                .any(|d| d.contains("parse clocks") && d.contains(CLOCK_REL) && d.contains("held")),
            "the freeze explains itself through the diagnostics: {:?}",
            diags
        );
    }

    #[test]
    fn the_planner_holds_content_next_to_an_empty_ledger() {
        let dir = clock_fixture();
        let d = dir.path();
        g(d, &["checkout", "-q", "other"]);
        commit_clock(d, "");
        let before = branch_clock(d, "other");
        let foreign = g(d, &["show", "other:docs/todo.md"]);
        g(d, &["checkout", "-q", "dev"]);
        write(d, "docs/todo.md", &todo(&["T-000001", "T-000003"]));
        write(d, "docs/done.md", "an independent document\n");
        let mut diags = Vec::new();
        plumb_into_branch(
            &gb(),
            d,
            "other",
            &["docs".to_string(), ".sdh/edit-clocks".to_string()],
            "me",
            &[],
            &None,
            &mut diags,
        )
        .unwrap();
        assert_eq!(g(d, &["show", "other:docs/todo.md"]), foreign);
        assert_eq!(branch_clock(d, "other"), before);
        assert!(diags.iter().any(|d| d.contains(CLOCK_REL)), "{diags:?}");
        assert_eq!(
            g(d, &["show", "other:docs/done.md"]).trim(),
            "an independent document"
        );
    }

    // ----- T-000274: write-side stamping at the auto-commit path -----------

    fn stamp_fixture() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        write(d, "docs/todo.md", &todo(&["T-000001"]));
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "base"]);
        dir
    }

    #[test]
    fn incoming_tasks_use_the_committed_clocks_and_author() {
        assert_import_clocks_from_commit(false);
    }

    #[test]
    fn clock_only_task_import_preserves_the_author() {
        assert_import_clocks_from_commit(true);
    }

    fn assert_import_clocks_from_commit(clock_only: bool) {
        use crate::sync::clock_stamp::stamp_file_baseline;
        use crate::sync::edit_clocks::{ledger_path, render_protocol, ClockLedger};
        use crate::sync::merge_by_id::SharedFileKind;
        let dir = stamp_fixture();
        let root = dir.path();
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        let id = db
            .insert_local_repository(root.to_str().unwrap(), "incoming", None, None)
            .unwrap()
            .id;
        let done = "## 2026-11-27\n- T-000001 | task T-000001 | v1.0.0\n";
        write(root, DONE_REL, done);
        g(root, &["add", DONE_REL]);
        g(root, &["commit", "-qm", "both rows before activation"]);
        crate::sync::tasks::sync_tasks_for_repo(&db, id).unwrap();
        record_own_commit(&db, &gb(), root, id, None);
        let pre_head = g(root, &["rev-parse", "HEAD"]);
        assert_eq!(db.list_tasks_by_repo(id, "done").unwrap().len(), 1);
        let todo = if clock_only {
            std::fs::read_to_string(root.join(TODO_REL)).unwrap()
        } else {
            todo(&["T-000001"]).replace("| open |", "| in-progress |")
        };
        let ledger = |rel, kind, text, t| {
            let mut l = ClockLedger::new(rel);
            stamp_file_baseline(kind, text, &mut l, t, "fixture");
            l.serialize().unwrap()
        };
        let committed = ledger(TODO_REL, SharedFileKind::Todo, &todo, 500);
        write(root, TODO_REL, &todo);
        write(root, CLOCK_REL, &committed);
        write(
            root,
            &ledger_path(DONE_REL),
            &ledger(DONE_REL, SharedFileKind::Done, done, 300),
        );
        write(
            root,
            PROTOCOL_PATH,
            &render_protocol("2026-11-28T00:00:00Z", "abc"),
        );
        g(root, &["add", "-A"]);
        g(
            root,
            &["commit", "-qm", "reopen\n\nSDH-Participant: helper"],
        );
        record_own_commit(&db, &gb(), root, id, Some(&pre_head));
        assert_eq!(
            stored_pair(&ss::read_shared_import(&db, id), TODO_REL).and_then(|(_, commit)| commit),
            Some(pre_head),
            "Phase B may stage pending edits but cannot mark them imported",
        );
        write(
            root,
            CLOCK_REL,
            &ledger(TODO_REL, SharedFileKind::Todo, &todo, 100),
        );
        // This is a parser/ledger fixture without a published owner origin.
        // Exercise the pinned importer directly, not the production gate.
        let repo = db.get_repository(id).unwrap();
        let head = g(root, &["rev-parse", "HEAD"]);
        let import_pinned = || {
            import_mirror_commit(
                &db,
                &gb(),
                &repo,
                root,
                &head,
                Some(&sample_structure()),
                &IMPORT_FILES,
            )
            .unwrap()
        };
        import_pinned();
        assert_eq!(db.list_tasks_by_repo(id, "todo").unwrap().len(), 1);
        assert!(db.list_tasks_by_repo(id, "done").unwrap().is_empty());
        write(root, CLOCK_REL, &committed);
        import_pinned();
        let events = db
            .read_timeline_filtered(
                &crate::models::TimelineFilter {
                    start_date: "1970-01-01".into(),
                    end_date: "2100-01-01".into(),
                    event_kinds: None,
                    project_ids: None,
                    repo_ids: Some(vec![id]),
                    search: None,
                    author: None,
                    author_is_me: false,
                },
                0,
                100,
            )
            .unwrap();
        let reopened: Vec<_> = events
            .iter()
            .filter(|e| e.event_type == "reopened")
            .collect();
        assert_eq!(reopened.len(), 1, "{events:?}");
        assert_eq!(reopened[0].author.as_deref(), Some("helper"));
    }

    fn worktree_clock(d: &Path) -> Option<String> {
        let p = d.join(CLOCK_REL);
        std::fs::read_to_string(p).ok()
    }

    #[test]
    fn stamping_marks_exactly_the_worktree_delta() {
        let dir = stamp_fixture();
        let d = dir.path();
        // Edit one field (status) of the one row in the work tree.
        let edited = todo(&["T-000001"]).replace("| open |", "| review |");
        write(d, "docs/todo.md", &edited);
        stamp_worktree_clocks(&gb(), d);
        let json = worktree_clock(d).expect("ledger written");
        use crate::sync::edit_clocks::{field_key, row_key, ClockLedger};
        let l = ClockLedger::parse(json.as_bytes(), CLOCK_REL).unwrap();
        assert!(l.get(&row_key("T-000001")).is_some(), "row key stamped");
        assert!(
            l.get(&field_key("T-000001", 4)).is_some(),
            "the changed field stamped"
        );
        assert!(
            l.get(&field_key("T-000001", 1)).is_none(),
            "untouched fields must not restamp"
        );
        assert!(l.entries.values().all(|e| e.src.starts_with("w:")));
        assert!(!l.entries.values().any(|e| e.del));
    }

    #[test]
    fn no_worktree_edit_writes_no_ledger() {
        let dir = stamp_fixture();
        let d = dir.path();
        stamp_worktree_clocks(&gb(), d);
        assert!(worktree_clock(d).is_none(), "inert without a delta");
    }

    #[cfg(windows)]
    #[test]
    fn failed_atomic_clock_write_holds_both_paths() {
        let dir = stamp_fixture();
        let d = dir.path();
        let original = ledger_json(&[("r:OLD", "keep", 50, false)]);
        commit_clock(d, &original);
        let clock = d.join(CLOCK_REL);
        let mut permissions = std::fs::metadata(&clock).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&clock, permissions.clone()).unwrap();
        write(
            d,
            TODO_REL,
            &todo(&["T-000001"]).replace("| open |", "| review |"),
        );
        let mut diags = Vec::new();
        let result = stamp_worktree(&gb(), d, &[TODO_REL.into(), CLOCK_REL.into()], &mut diags);
        permissions.set_readonly(false);
        std::fs::set_permissions(&clock, permissions).unwrap();
        let held = result.unwrap();
        assert_eq!(held, BTreeSet::from([TODO_REL.into(), CLOCK_REL.into()]));
        assert_eq!(worktree_clock(d).unwrap(), original);
        assert!(diags.iter().any(|d| d.starts_with(CLOCK_REL)), "{diags:?}");
    }

    #[test]
    fn stamping_preserves_the_ledgers_existing_entries() {
        let dir = stamp_fixture();
        let d = dir.path();
        // HEAD carries a ledger with an entry the new diff does not touch.
        write(d, CLOCK_REL, &ledger_json(&[("r:OLD", "hold", 50, false)]));
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "with clock"]);
        let edited = todo(&["T-000001"]).replace("| open |", "| review |");
        write(d, "docs/todo.md", &edited);
        stamp_worktree_clocks(&gb(), d);
        use crate::sync::edit_clocks::ClockLedger;
        let l = ClockLedger::parse(worktree_clock(d).unwrap().as_bytes(), CLOCK_REL).unwrap();
        assert_eq!(l.entries.get("r:OLD").map(|e| e.t), Some(50));
        assert!(l.entries.len() > 1);
    }

    #[test]
    fn whole_file_add_edit_delete_stamp_their_artifact_ledger() {
        let dir = stamp_fixture();
        let d = dir.path();
        let spec = vec!["docs/InOutBox".to_string(), "docs/todo.md".to_string()];
        let rel = "docs/InOutBox/outbox/x/REQ-001_test.md";
        let clock_rel = format!(
            "{}/{}",
            crate::sync::edit_clocks::CLOCKS_DIR,
            crate::sync::edit_clocks::ledger_file_name(rel)
        );
        // A brand-new untracked artifact stamps live with its content hash.
        write(d, ".gitattributes", "docs/InOutBox/** text eol=lf\n");
        write(d, rel, "the request body\r\nline two\n");
        let ack = "docs/InOutBox/inbox/x/ANNOUNCE-001_test.md.ack/reader";
        write(d, ack, "");
        stamp_whole_file_clocks(&gb(), d, &spec);
        let json = std::fs::read_to_string(d.join(&clock_rel)).expect("artifact ledger written");
        let l = crate::sync::edit_clocks::ClockLedger::parse(json.as_bytes(), &clock_rel).unwrap();
        use crate::sync::edit_clocks::{value_hash, FILE_KEY};
        let e = l.get(FILE_KEY).expect("file key present");
        assert!(
            !d.join(crate::sync::edit_clocks::CLOCKS_DIR)
                .join(crate::sync::edit_clocks::ledger_file_name(ack))
                .exists(),
            "an acknowledgement is transported, not UTC-stamped"
        );
        assert!(!e.del);
        assert_eq!(e.h, value_hash(b"the request body\nline two\n"));
        let t_add = e.t;
        // A byte-identical pass does not restamp.
        let before = std::fs::read_to_string(d.join(&clock_rel)).unwrap();
        stamp_whole_file_clocks(&gb(), d, &spec);
        assert_eq!(std::fs::read_to_string(d.join(&clock_rel)).unwrap(), before);
        // Commit, then edit: the stamp refreshes with the new hash.
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "add req"]);
        let committed = git_sync::show_file(&gb(), d, "HEAD", rel).unwrap().unwrap();
        assert_eq!(e.h, value_hash(&committed));
        write(d, rel, "the request body v2");
        stamp_whole_file_clocks(&gb(), d, &spec);
        let json = std::fs::read_to_string(d.join(&clock_rel)).unwrap();
        let l = crate::sync::edit_clocks::ClockLedger::parse(json.as_bytes(), &clock_rel).unwrap();
        let e = l.get(FILE_KEY).unwrap();
        assert_eq!(e.h, value_hash("the request body v2".as_bytes()));
        assert!(e.t >= t_add);
        // Commit, then delete: the tombstone lands in the artifact ledger.
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "edit req"]);
        std::fs::remove_file(d.join(rel)).unwrap();
        stamp_whole_file_clocks(&gb(), d, &spec);
        let json = std::fs::read_to_string(d.join(&clock_rel)).unwrap();
        let l = crate::sync::edit_clocks::ClockLedger::parse(json.as_bytes(), &clock_rel).unwrap();
        assert!(l.get(FILE_KEY).unwrap().del, "deletion is a tombstone");
    }

    #[test]
    fn whole_file_stamping_skips_task_files_and_sdh_internals() {
        let dir = stamp_fixture();
        let d = dir.path();
        let spec = vec!["docs/todo.md".to_string(), ".sdh/edit-clocks".to_string()];
        // A dirty task file must not grow a whole-file ledger of its own
        // (it is entity-tracked), and neither must a ledger file itself.
        let edited = todo(&["T-000001"]).replace("| open |", "| review |");
        write(d, "docs/todo.md", &edited);
        write(d, CLOCK_REL, "{\"format\":1}");
        stamp_whole_file_clocks(&gb(), d, &spec);
        let task_clock = format!(
            "{}/{}",
            crate::sync::edit_clocks::CLOCKS_DIR,
            crate::sync::edit_clocks::ledger_file_name("docs/todo.md")
        );
        // docs/todo.md's ledger exists only as the entity ledger we just
        // wrote manually — the whole-file pass must not have touched it.
        assert_eq!(
            std::fs::read_to_string(d.join(&task_clock)).unwrap(),
            "{\"format\":1}"
        );
        let inner_clock = format!(
            "{}/{}",
            crate::sync::edit_clocks::CLOCKS_DIR,
            crate::sync::edit_clocks::ledger_file_name(CLOCK_REL)
        );
        assert!(
            !d.join(&inner_clock).exists(),
            "a ledger never gets a ledger of its own"
        );
    }

    #[test]
    fn a_corrupt_worktree_ledger_freezes_stamping() {
        let dir = stamp_fixture();
        let d = dir.path();
        write(d, CLOCK_REL, "{corrupt");
        let edited = todo(&["T-000001"]).replace("| open |", "| review |");
        write(d, "docs/todo.md", &edited);
        stamp_worktree_clocks(&gb(), d);
        assert_eq!(
            worktree_clock(d).as_deref(),
            Some("{corrupt"),
            "corruption is frozen, never silently rewritten"
        );
    }

    // ----- T-000267/D1a: clocked resolution in the plumbing planner --------

    /// Both sides edited the same row's status away from the base's `open`:
    /// dev carries `review` (stamped at `t_ours`), other carries `done`
    /// (stamped at `t_theirs`), each side's ledger committed on its branch.
    /// `with_protocol` commits `.sdh/protocol.json` on dev. Returns the todo
    /// the plumbing writes onto `other`.
    fn clocked_plumb(t_ours: i64, t_theirs: i64, with_protocol: bool) -> String {
        use crate::sync::clock_stamp::stamp_file_delta;
        use crate::sync::edit_clocks::{render_protocol, ClockLedger};
        use crate::sync::merge_by_id::SharedFileKind;
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        let base = todo(&["T-000001"]);
        write(d, "docs/todo.md", &base);
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "base"]);
        g(d, &["checkout", "-q", "-b", "other"]);
        // Their side: status done, ledger stamped at t_theirs.
        let theirs = base.replace("| open |", "| done |");
        write(d, "docs/todo.md", &theirs);
        let mut lth = ClockLedger::new("docs/todo.md");
        stamp_file_delta(
            SharedFileKind::Todo,
            &base,
            &theirs,
            &mut lth,
            t_theirs,
            "src-theirs",
        );
        write(d, CLOCK_REL, &lth.serialize().unwrap());
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "theirs done"]);
        g(d, &["checkout", "-q", "dev"]);
        // Our side: status review, ledger stamped at t_ours.
        let ours = base.replace("| open |", "| review |");
        write(d, "docs/todo.md", &ours);
        let mut lou = ClockLedger::new("docs/todo.md");
        stamp_file_delta(
            SharedFileKind::Todo,
            &base,
            &ours,
            &mut lou,
            t_ours,
            "src-ours",
        );
        write(d, CLOCK_REL, &lou.serialize().unwrap());
        if with_protocol {
            write(
                d,
                ".sdh/protocol.json",
                &render_protocol("2026-11-27T00:00:00Z", "abc"),
            );
        }
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "ours review"]);
        let spec = vec!["docs/todo.md".to_string(), ".sdh/edit-clocks".to_string()];
        plumb_into_branch(&gb(), d, "other", &spec, "me", &[], &None, &mut Vec::new()).unwrap();
        g(d, &["show", "other:docs/todo.md"])
    }

    #[test]
    fn post_activation_the_later_utc_stamp_wins_regardless_of_side() {
        // Their edit is LATER (200 > 100): theirs wins although the merge
        // runs on dev — positional resolution would have kept ours.
        let got = clocked_plumb(100, 200, true);
        assert!(
            got.contains("| done |"),
            "theirs must win:
{}",
            got
        );
        assert!(!got.contains("| review |"));
        // And the mirror: our edit later — ours wins.
        let got = clocked_plumb(300, 200, true);
        assert!(
            got.contains("| review |"),
            "ours must win:
{}",
            got
        );
    }

    #[test]
    fn pre_activation_resolution_stays_positional() {
        // Identical fixture without the protocol file: ours wins positionally
        // even though their stamp is later — the gate is real.
        let got = clocked_plumb(100, 200, false);
        assert!(
            got.contains("| review |"),
            "positional ours:
{}",
            got
        );
    }

    // ----- T-000273: file-level clocked resolution -------------------------

    const REQ_REL: &str = "docs/InOutBox/outbox/x/REQ-001_t.md";

    #[test]
    fn returning_participant_cannot_publish_a_future_tombstone() {
        use crate::sync::edit_clocks::render_protocol;
        // The participant's fork is not a recipient until reconnect. Neither
        // side's version of the artifact should replace the other on return.
        let dir = stamp_fixture();
        let d = dir.path();
        write(d, REQ_REL, "request\n");
        let path = req_clock_rel();
        let t = unix_now();
        write(d, &path, &file_ledger(t - 120, "owner", Some("request\n")));
        write(
            d,
            PROTOCOL_PATH,
            &render_protocol("2026-11-27T00:00:00Z", "abc"),
        );
        g(d, &["add", "-A"]);
        g(d, &["commit", "-qm", "active fleet"]);
        g(d, &["checkout", "-qb", "offline"]);
        std::fs::remove_file(d.join(REQ_REL)).unwrap();
        let future = file_ledger(t + 48 * 3600, "wrong-clock", None);
        write(d, &path, &future);
        g(d, &["add", "-A"]);
        g(d, &["commit", "-qm", "offline deletion"]);
        let offline = g(d, &["rev-parse", "HEAD"]);
        g(d, &["checkout", "-q", "dev"]);
        write(d, REQ_REL, "owner updated request\n");
        write(
            d,
            &path,
            &file_ledger(t - 20, "owner", Some("owner updated request\n")),
        );
        g(d, &["add", "-A"]);
        g(d, &["commit", "-qm", "edit while participant offline"]);
        let spec = vec![REQ_REL.to_string(), path.clone()];
        let mut diags = Vec::new();
        let out = |diags: &mut Vec<String>| {
            plumb_into_branch(&gb(), d, "offline", &spec, "owner", &[], &None, diags).unwrap()
        };
        assert_eq!(out(&mut diags), BranchCommit::NothingToCommit);
        assert_eq!(g(d, &["rev-parse", "offline"]), offline);
        assert!(
            diags
                .iter()
                .any(|e| e.contains(&path) && e.contains("freezes file")),
            "{diags:?}"
        );
        // The stopped participant repairs the authoritative future register
        // before rejoining; the recorded deletion was later than the edit.
        g(d, &["checkout", "-q", "offline"]);
        let repaired = file_ledger(t - 10, "corrected", None);
        write(d, &path, &repaired);
        g(d, &["add", "-A"]);
        g(d, &["commit", "-qm", "repair clock on affected tip"]);
        g(d, &["checkout", "-q", "dev"]);
        diags.clear();
        assert_eq!(out(&mut diags), BranchCommit::NothingToCommit);
        assert!(diags.iter().all(|e| !e.contains("far-future")), "{diags:?}");
        assert_eq!(g(d, &["show", &format!("offline:{path}")]), repaired);
    }

    #[test]
    fn colliding_legacy_registers_wait_for_the_clock_path_gate() {
        use crate::sync::clock_stamp::stamp_whole_file_change;
        use crate::sync::edit_clocks::{
            encoded_ledger_path, ledger_path, render_protocol, ClockLedger, FILE_KEY,
        };
        let dir = stamp_fixture();
        let root = dir.path();
        let deleted = "docs/InOutBox/outbox/x/REQ-009.md";
        let live = "docs/InOutBox/outbox/x--REQ-009.md";
        let legacy = ledger_path(deleted);
        assert_eq!(legacy, ledger_path(live));
        let dead_path = encoded_ledger_path(deleted).unwrap();
        let live_path = encoded_ledger_path(live).unwrap();
        assert_ne!(dead_path, live_path);
        assert!(encoded_ledger_path(TODO_REL).is_none());
        write(
            root,
            PROTOCOL_PATH,
            &render_protocol("2026-11-28T00:00:00Z", "abc"),
        );
        g(root, &["add", PROTOCOL_PATH]);
        g(root, &["commit", "-qm", "active"]);
        let register = |rel, before, after| {
            let mut ledger = ClockLedger::new(rel);
            stamp_whole_file_change(before, after, &mut ledger, 150, rel);
            ledger.serialize().unwrap()
        };
        g(root, &["checkout", "-qb", "old"]);
        let dead_bytes = register(deleted, Some(b"obsolete\n"), None);
        write(root, &legacy, &dead_bytes);
        g(root, &["add", &legacy]);
        g(
            root,
            &["commit", "-qm", "old writer deleted the nested artifact"],
        );
        g(root, &["checkout", "-q", "dev"]);
        let live_bytes = register(live, None, Some(b"independent\n"));
        write(root, &legacy, &live_bytes);
        write(root, live, "independent\n");
        g(root, &["add", &legacy, live]);
        g(
            root,
            &["commit", "-qm", "another old writer used the same slot"],
        );
        let spec = vec![
            "docs/InOutBox".to_owned(),
            crate::sync::edit_clocks::CLOCKS_DIR.to_owned(),
        ];
        let mut diags = Vec::new();
        let plan = |target, migrate, diags: &mut Vec<String>| {
            shared_commit_on_tip_with_layout(
                &gb(),
                root,
                "dev",
                target,
                "owner",
                &spec,
                &[],
                &None,
                migrate,
                diags,
                None,
                false,
            )
            .unwrap()
        };
        assert!(plan("old", false, &mut diags).is_none(), "{diags:?}");
        assert!(
            diags
                .iter()
                .any(|d| d.contains(deleted) && d.contains(live)),
            "{diags:?}"
        );
        diags.clear();
        let upgraded = plan("old", true, &mut diags).expect("compatible writers can migrate");
        assert!(diags.is_empty(), "{diags:?}");
        let stored = |rel| g(root, &["show", &format!("{upgraded}:{rel}")]);
        let dead = ClockLedger::parse_at(stored(&dead_path).as_bytes(), &dead_path).unwrap();
        let new = ClockLedger::parse_at(stored(&live_path).as_bytes(), &live_path).unwrap();
        assert_eq!(dead.file, deleted);
        assert!(dead.tombstone(FILE_KEY, unix_now()).is_some());
        assert_eq!(new.file, live);
        assert!(new
            .live_stamp(FILE_KEY, b"independent\n", unix_now())
            .is_some());
        assert_eq!(stored(&legacy), dead_bytes);
        assert!(plan(&upgraded, true, &mut diags).is_none(), "{diags:?}");
    }

    fn req_clock_rel() -> String {
        format!(
            "{}/{}",
            crate::sync::edit_clocks::CLOCKS_DIR,
            crate::sync::edit_clocks::ledger_file_name(REQ_REL)
        )
    }

    fn file_ledger(t: i64, src: &str, content: Option<&str>) -> String {
        use crate::sync::edit_clocks::{ClockEntry, ClockLedger, FILE_KEY};
        let mut l = ClockLedger::new(REQ_REL);
        l.entries.insert(
            FILE_KEY.to_string(),
            ClockEntry {
                h: content
                    .map(|c| crate::sync::edit_clocks::value_hash(c.as_bytes()))
                    .unwrap_or_default(),
                t,
                src: src.to_string(),
                del: content.is_none(),
            },
        );
        l.serialize().unwrap()
    }

    /// Two-branch fixture for file-level resolution: dev is checked out,
    /// `other` is the plumbing target. Setup closure receives the repo dir
    /// and the branch names so each test arranges the artifact and the
    /// ledgers; returns the plumbing target branch's post-plumb state of
    /// the artifact plus the diagnostics.
    fn clocked_file_plumb(with_protocol: bool, setup: impl Fn(&Path)) -> (bool, Vec<String>) {
        use crate::sync::edit_clocks::render_protocol;
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        write(d, "README.md", "x\n");
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "base"]);
        g(d, &["checkout", "-q", "-b", "other"]);
        g(d, &["checkout", "-q", "dev"]);
        setup(d);
        if with_protocol {
            write(
                d,
                ".sdh/protocol.json",
                &render_protocol("2026-11-27T00:00:00Z", "abc"),
            );
        }
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "setup"]);
        // Everything the setup wrote lands on dev; the `other` branch is
        // arranged by the setup through explicit branch commits.
        let spec = vec!["docs/InOutBox".to_string(), ".sdh/edit-clocks".to_string()];
        let mut diags = Vec::new();
        plumb_into_branch(&gb(), d, "other", &spec, "me", &[], &None, &mut diags).unwrap();
        let present = git_sync::blob_sha_at(&gb(), d, "other", REQ_REL)
            .unwrap()
            .is_some();
        (present, diags)
    }

    /// Commit files onto `other` without checking it out: stage in a temp
    /// index via the work tree is fragile, so the helper writes through a
    /// plumbing commit arranged on the branch directly.
    fn arrange_other(d: &Path, artifact: Option<&str>, ledger: Option<&str>) {
        // Commit the arranged state on top of `other` through a linked work
        // tree OUTSIDE the repo — an inside one would be swept into dev's
        // own `git add -A` before it is removed.
        let outside = tempfile::TempDir::new().unwrap();
        let wt = outside.path().join("arrange");
        g(d, &["worktree", "add", "-q", wt.to_str().unwrap(), "other"]);
        let aw = std::path::PathBuf::from(&wt);
        if let Some(c) = artifact {
            write(&aw, REQ_REL, c);
        } else {
            let _ = std::fs::remove_file(aw.join(REQ_REL));
        }
        let clock_rel = req_clock_rel();
        if let Some(l) = ledger {
            write(&aw, &clock_rel, l);
        }
        g(&aw, &["add", "-A"]);
        // `--allow-empty`: arranging neither artifact nor ledger means the
        // branch simply stays — the state is what matters, not the commit.
        g(
            &aw,
            &["commit", "-q", "--allow-empty", "-m", "arrange other"],
        );
        g(d, &["worktree", "remove", "--force", wt.to_str().unwrap()]);
        drop(outside);
    }

    #[test]
    fn a_tombstone_suppresses_the_stale_copy_publish() {
        // The REQ-018 kill: dev's work tree holds a stale copy (live t=100),
        // the fleet tombstone is newer (t=300, riding the target branch's
        // ledger). Plumbing must NOT publish — and must say why.
        let dir_setup = |d: &Path| {
            write(d, REQ_REL, "the request body");
            write(
                d,
                &req_clock_rel(),
                &file_ledger(100, "src-ours", Some("the request body")),
            );
            arrange_other(d, None, Some(&file_ledger(300, "src-fleet", None)));
        };
        let (present, diags) = clocked_file_plumb(true, dir_setup);
        assert!(!present, "the stale copy must not publish into the branch");
        assert!(
            diags.iter().any(|d| d.contains("held back")),
            "the suppression explains itself: {:?}",
            diags
        );
    }

    #[test]
    fn a_tombstone_deletes_the_branch_copy() {
        // dev deleted the file fleet-wide; the participant branch still
        // holds it. The clock verdict propagates the deletion — the channel
        // whose absence kept REQ-065 littered in the participant branch.
        let dir_setup = |d: &Path| {
            // dev: no artifact, tombstone ledger.
            write(d, &req_clock_rel(), &file_ledger(300, "src-fleet", None));
            arrange_other(
                d,
                Some("the request body"),
                Some(&file_ledger(100, "src-ours", Some("the request body"))),
            );
        };
        let (present, _diags) = clocked_file_plumb(true, dir_setup);
        assert!(!present, "the deletion must propagate into the branch");
    }

    #[test]
    fn a_simple_add_still_publishes() {
        // No clock evidence at all: the positional publish stands.
        let dir_setup = |d: &Path| {
            write(d, REQ_REL, "the request body");
        };
        let (present, _diags) = clocked_file_plumb(false, dir_setup);
        assert!(present, "a simple add publishes as before");
    }

    #[test]
    fn an_unstamped_add_after_activation_is_held() {
        let (present, diags) = clocked_file_plumb(true, |d| {
            write(d, REQ_REL, "the request body");
        });
        assert!(!present);
        assert!(diags.iter().any(|d| d.contains("missing edit clocks")));
    }

    #[test]
    fn a_legitimate_readd_publishes_over_the_tombstone() {
        // Live t=400 beats tombstone t=300: the re-add is the fleet winner
        // and dev holds its content — it publishes.
        let dir_setup = |d: &Path| {
            write(d, REQ_REL, "the re-added body");
            write(
                d,
                &req_clock_rel(),
                &file_ledger(400, "src-readd", Some("the re-added body")),
            );
            arrange_other(d, None, Some(&file_ledger(300, "src-fleet", None)));
        };
        let (present, _diags) = clocked_file_plumb(true, dir_setup);
        assert!(present, "the winning re-add must publish");
    }

    #[test]
    fn a_superseded_copy_does_not_publish_even_without_a_tombstone() {
        // The fleet winner is content X (t=400) living on a third machine;
        // dev's copy is the older different content C. Not a deletion —
        // simply superseded: no publish, a diag explains.
        let dir_setup = |d: &Path| {
            write(d, REQ_REL, "older content");
            write(
                d,
                &req_clock_rel(),
                &file_ledger(400, "src-fleet", Some("the fleet content")),
            );
            arrange_other(d, None, None);
        };
        let (present, diags) = clocked_file_plumb(true, dir_setup);
        assert!(!present, "the superseded copy must not publish");
        assert!(
            diags.iter().any(|d| d.contains("superseded")),
            "explained: {:?}",
            diags
        );
    }

    #[test]
    fn pre_activation_the_stale_copy_publishes_positionally() {
        // The fixture's honesty control: identical to the ping-pong kill
        // but without the protocol — the positional machinery publishes,
        // reproducing the oscillation the archaeology documented.
        let dir_setup = |d: &Path| {
            write(d, REQ_REL, "the request body");
            write(
                d,
                &req_clock_rel(),
                &file_ledger(100, "src-ours", Some("the request body")),
            );
            arrange_other(d, None, Some(&file_ledger(300, "src-fleet", None)));
        };
        let (present, _diags) = clocked_file_plumb(false, dir_setup);
        assert!(
            present,
            "pre-activation the positional publish reproduces the ping-pong"
        );
    }

    #[test]
    fn file_winner_classification() {
        use crate::sync::edit_clocks::{value_hash, ClockEntry};
        let live = ClockEntry {
            h: value_hash(b"X"),
            t: 100,
            src: "s".to_string(),
            del: false,
        };
        assert!(matches!(
            file_winner(&live, Some(b"X"), Some(b"Y")),
            FileWinner::OursHolds
        ));
        assert!(matches!(
            file_winner(&live, Some(b"Y"), Some(b"X")),
            FileWinner::TheirsHolds
        ));
        assert!(matches!(
            file_winner(&live, Some(b"Y"), Some(b"Z")),
            FileWinner::NeitherHolds
        ));
        let tomb = ClockEntry {
            h: String::new(),
            t: 200,
            src: "s".to_string(),
            del: true,
        };
        assert!(matches!(
            file_winner(&tomb, Some(b"X"), None),
            FileWinner::Tombstone
        ));
    }

    // ----- T-000267: the merge driver's clocked twin ------------------------

    /// The driver's post-activation merge reads both sides' ledgers from the
    /// REFS (HEAD and the merging rev), never from the work tree — prove the
    /// union reaches the resolution: their later stamp wins although the
    /// work tree is ours.
    #[test]
    fn version_gte_compares_numeric_triples() {
        assert!(version_gte("1.25.0", "1.25.0"));
        assert!(version_gte("1.26.3", "1.25.0"));
        assert!(version_gte("2.0.0", "1.25.0"));
        assert!(!version_gte("1.24.6", "1.25.0"));
        assert!(!version_gte("0.99.99", "1.25.0"));
        assert!(!version_gte("garbage", "1.25.0"));
        assert!(!version_gte("1.25.0", "garbage"));
        assert!(!version_gte("1.25.1.extra", "1.25.1"));
    }

    #[test]
    fn overlapping_req_edits_use_the_clock_winner_in_a_real_merge() {
        assert_req_merge_uses_clock(false);
    }

    #[test]
    fn a_req_rename_does_not_inherit_the_losing_edit() {
        assert_req_merge_uses_clock(true);
    }

    fn assert_req_merge_uses_clock(rename: bool) {
        use crate::sync::edit_clocks::{
            ledger_path, render_protocol, value_hash, ClockEntry, ClockLedger, FILE_KEY,
        };
        let dir = stamp_fixture();
        let root = dir.path();
        let git = gb();
        register_merge_driver(&git, root).unwrap();
        crate::sync::shared_e2e_tests::arm_driver(root);
        let path = "docs/backend-requirements/REQ-009.md";
        let new_path = "docs/backend-requirements/REQ-010.md";
        let clock = ledger_path(path);
        let original = "# REQ-009\n\nbase value\n";
        let winner = if rename {
            original
        } else {
            "# REQ-009\n\nlater value\n"
        };
        let mut ledger = ClockLedger::new(path);
        ledger.stamp(
            FILE_KEY,
            ClockEntry {
                h: value_hash(original.as_bytes()),
                t: 100,
                src: "base".into(),
                del: false,
            },
        );
        write(root, &clock, &ledger.serialize().unwrap());
        write(root, path, original);
        write(
            root,
            PROTOCOL_PATH,
            &render_protocol("2026-11-28T00:00:00Z", "abc"),
        );
        write(
            root,
            ".gitattributes",
            ".sdh/edit-clocks/** merge=sdhclocks\n",
        );
        g(
            root,
            &["add", &clock, PROTOCOL_PATH, path, ".gitattributes"],
        );
        g(root, &["commit", "-qm", "baseline"]);
        g(root, &["checkout", "-qb", "peer"]);
        if rename {
            g(root, &["mv", path, new_path]);
            ledger.stamp(
                FILE_KEY,
                ClockEntry {
                    h: String::new(),
                    t: 300,
                    src: "later".into(),
                    del: true,
                },
            );
            write(root, &clock, &ledger.serialize().unwrap());
            let mut moved = ClockLedger::new(new_path);
            moved.stamp(
                FILE_KEY,
                ClockEntry {
                    h: value_hash(winner.as_bytes()),
                    t: 300,
                    src: "later".into(),
                    del: false,
                },
            );
            let moved_clock = ledger_path(new_path);
            write(root, &moved_clock, &moved.serialize().unwrap());
            g(root, &["add", &moved_clock]);
        } else {
            write(root, path, winner);
            ledger.stamp(
                FILE_KEY,
                ClockEntry {
                    h: value_hash(winner.as_bytes()),
                    t: 300,
                    src: "later".into(),
                    del: false,
                },
            );
            write(root, &clock, &ledger.serialize().unwrap());
        }
        g(root, &["commit", "-qam", "later edit"]);
        g(root, &["checkout", "-q", "dev"]);
        let other = "# REQ-009\n\nother value\n";
        write(root, path, other);
        let mut earlier = ClockLedger::new(path);
        earlier.stamp(
            FILE_KEY,
            ClockEntry {
                h: value_hash(other.as_bytes()),
                t: 200,
                src: "earlier".into(),
                del: false,
            },
        );
        write(root, &clock, &earlier.serialize().unwrap());
        g(root, &["commit", "-qam", "earlier edit"]);
        let local = g(root, &["rev-parse", "HEAD"]);
        let remote = g(root, &["rev-parse", "peer"]);
        let base = git_sync::merge_base(&git, root, &local, &remote).unwrap();
        let plan = shortcuts::plan(
            &git,
            root,
            &local,
            &remote,
            base.as_deref(),
            &[
                "docs/backend-requirements/".into(),
                ".sdh/edit-clocks/".into(),
            ],
        )
        .unwrap();
        assert!(plan.whole_file_resolutions.contains(path));
        let result = merge_checked(
            &git,
            root,
            "dev",
            &local,
            "peer",
            &remote,
            "merge peer",
            &plan.corrections,
            &plan.whole_file_resolutions,
        )
        .unwrap();
        assert!(matches!(result, MergeAttempt::Merged), "{result:?}");
        assert_eq!(
            std::fs::read_to_string(root.join(if rename { new_path } else { path }))
                .unwrap()
                .replace("\r\n", "\n"),
            winner
        );
        if rename {
            assert!(!root.join(path).exists());
        }
    }

    #[test]
    fn current_transport_merge_remains_publishable() {
        use crate::sync::edit_clocks::{ledger_path, render_protocol, ClockLedger};
        let dir = stamp_fixture();
        let root = dir.path();
        let baseline = g(root, &["rev-parse", "HEAD"]);
        let local_path = "docs/backend-requirements/REQ-001.md";
        let incoming_path = "docs/backend-requirements/REQ-002.md";
        let pair = |path: &str, bytes: &[u8]| {
            let mut ledger = ClockLedger::new(path);
            crate::sync::clock_stamp::stamp_whole_file_change(
                None,
                Some(bytes),
                &mut ledger,
                100,
                "fixture",
            );
            [
                FileChange {
                    rel_path: path.into(),
                    content: Some(FileContent::Bytes(bytes.to_vec())),
                },
                FileChange {
                    rel_path: ledger_path(path).into(),
                    content: Some(FileContent::Bytes(ledger.serialize().unwrap().into_bytes())),
                },
            ]
        };
        write(
            root,
            PROTOCOL_PATH,
            &render_protocol("2026-11-28T00:00:00Z", &baseline),
        );
        g(root, &["add", PROTOCOL_PATH]);
        g(root, &["commit", "-qm", "protocol for transport fixture"]);
        g(root, &["checkout", "-qb", "peer"]);
        for file in pair(incoming_path, b"incoming\n") {
            let Some(FileContent::Bytes(bytes)) = file.content else {
                unreachable!()
            };
            write(
                root,
                file.rel_path.to_str().unwrap(),
                std::str::from_utf8(&bytes).unwrap(),
            );
        }
        g(root, &["add", "docs/backend-requirements", ".sdh"]);
        g(root, &["commit", "-qm", "incoming"]);
        let remote = g(root, &["rev-parse", "HEAD"]);
        g(root, &["checkout", "-q", "dev"]);
        let git = gb();
        let parent = g(root, &["rev-parse", "HEAD"]);
        let (subject, body) = commit_message("owner");
        let local = git_sync::commit_files_onto_rev(
            &git,
            root,
            &parent,
            &pair(local_path, b"local transport\n"),
            &format!("{subject}\n\n{body}"),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )
        .unwrap()
        .unwrap();
        assert!(git_sync::transport::install_current(&git, root, "dev", &parent, &local).unwrap());
        assert!(matches!(
            ff_current(
                &git,
                root,
                "refs/heads/peer",
                &shared_pathspec(Role::Main, "owner", true),
                Role::Main,
                "owner",
                "dev",
                true,
                false,
                None,
            )
            .unwrap(),
            FfResult::Merged
        ));
        let merged = g(root, &["rev-parse", "HEAD"]);
        assert!(commits_are_ours(&git, root, &merged, Some(&remote), true, true).unwrap());
        assert_eq!(g(root, &["rev-parse", "HEAD^2"]), remote);
        assert!(matches!(
            classify_local_commits(&git, root, &merged, Some(&remote), true, true, true).unwrap(),
            LocalCommits::Owned
        ));
    }

    #[test]
    fn deleted_shared_head_is_pruned_and_a_stale_lease_cannot_recreate_it() {
        let fx = two_installs();
        let root = &fx.main_dir;
        let git = gb();
        g(
            root,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/master:refs/remotes/origin/master",
            ],
        );
        let tip = g(root, &["rev-parse", "HEAD"]);
        g(&fx.origin, &["update-ref", "-d", "refs/heads/dev"]);
        let result =
            git_sync::push_refs_checked(&git, root, REMOTE, &[(&tip, "dev", Some(&tip))]).unwrap();
        assert!(matches!(result[0].1, PushOutcome::RejectedNonFastForward));
        git_sync::fetch_shared_heads(&git, root).unwrap();
        assert!(git_sync::rev_parse(&git, root, "refs/remotes/origin/dev")
            .unwrap()
            .is_none());
        assert!(fx.remote_rev("dev").is_none());
        g(&fx.origin, &["update-ref", "refs/heads/dev", &tip]);
        git_sync::fetch_shared_heads(&git, root).unwrap();
        assert_eq!(
            git_sync::rev_parse(&git, root, "refs/remotes/origin/dev")
                .unwrap()
                .as_deref(),
            Some(tip.as_str())
        );
    }

    #[test]
    fn a_prepared_first_publication_is_not_a_deleted_owner_branch() {
        let fx = two_installs();
        let git = gb();
        let root = &fx.main_dir;
        g(&fx.origin, &["update-ref", "-d", "refs/heads/dev"]);
        git_sync::fetch_shared_heads(&git, root).unwrap();
        enable_shared_mode(&fx.main_db, &git, fx.main_repo, false).unwrap();
        let mut pass = run_phase_a(&fx.main_db, Some(&git), Some(fx.project_id));
        // The first commit succeeds locally, while its push is deferred.
        for p in &mut pass.passes {
            p.net_ok = false;
        }
        pass.finish(&fx.main_db, Some(&git));
        assert!(fx.remote_rev("dev").is_none());
        assert!(git_sync::blob_sha_at(&git, root, "dev", STRUCTURE_REL_PATH)
            .unwrap()
            .is_some());
        fx.sync_main();
        assert!(fx.remote_file("dev", STRUCTURE_REL_PATH).is_some());
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    fn only_a_fresh_owner_pass_activates_chronology_once() {
        let fx = two_installs();
        fx.enable_main();
        let git = gb();
        let pass = || run_phase_a(&fx.main_db, Some(&git), Some(fx.project_id));
        let mut stale = pass();
        for p in &mut stale.passes {
            p.fetched = false;
        }
        stale.finish_with_activation(&fx.main_db, Some(&git), true);
        assert!(fx.remote_file("dev", PROTOCOL_PATH).is_none());
        let out = pass().finish_with_activation(&fx.main_db, Some(&git), true);
        assert!(fx.remote_file("dev", PROTOCOL_PATH).is_some(), "{out:?}");
        let activation = fx.remote_rev("dev").unwrap();
        let out = fixture_activate_chronology(&fx.main_db, &git, fx.main_repo).unwrap();
        assert!(out.commit.is_none());
        assert_eq!(fx.remote_rev("dev").as_deref(), Some(activation.as_str()));
        let count = fx
            .main_db
            .list_sync_events(100, 0)
            .unwrap()
            .into_iter()
            .filter(|e| {
                e.details
                    .as_deref()
                    .is_some_and(|d| d.contains("chronology_activated") && d.contains(&activation))
            })
            .count();
        assert_eq!(count, 1);
    }

    /// T-000266: the activation commit carries the protocol file and the
    /// baseline-stamped ledgers onto dev, and the gate blocks until every
    /// participant publishes a chronology-capable version.
    #[test]
    fn activation_writes_protocol_and_baseline_ledgers() {
        let fx = two_installs();
        fx.make_participant_via_syncs();
        // The fleet still runs the pre-chronology build: the gate must block.
        // The syncs publish the binary's own version, which is 1.25.0+ since
        // the chronology release itself — the pre-chronology fleet is
        // simulated explicitly, or the test breaks on every version bump.
        for login in ["owner", "helper"] {
            write(
                &fx.main_dir,
                &format!(".sdh/app-versions/{}.json", login),
                "{\"app_version\":\"1.24.6\"}\n",
            );
        }
        g(&fx.main_dir, &["add", ".sdh/app-versions"]);
        g(
            &fx.main_dir,
            &["commit", "-q", "-m", "pre-chronology versions"],
        );
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        let gate = fixture_gate(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(!gate.active);
        assert!(
            !gate.ready,
            "1.24.x participants must not pass the gate: {:?}",
            gate.blockers
        );
        assert!(!gate.blockers.is_empty());
        // Both installs upgrade: their version files on dev say 1.25.0.
        for login in ["owner", "helper"] {
            write(
                &fx.main_dir,
                &format!(".sdh/app-versions/{}.json", login),
                "{\"app_version\":\"1.25.0\"}\n",
            );
        }
        // Real content to baseline-stamp: two live rows in docs/todo.md.
        write(
            &fx.main_dir,
            "docs/todo.md",
            &todo(&["T-000001", "T-000002"]),
        );
        // T-000273 artifact baseline coverage: two whole-file artifacts.
        let ack = "docs/InOutBox/outbox/helper/ANNOUNCE-001_test.md.ack/helper";
        write(&fx.main_dir, ack, "");
        g(&fx.main_dir, &["add", "-f", ack]);
        // The first has no ledger at all — activation must baseline-stamp it.
        write(
            &fx.main_dir,
            "docs/backend-requirements/REQ-001_fresh.md",
            "# REQ-001\n\nfresh artifact\n",
        );
        // The second carries an honest pre-activation ledger whose stamp
        // matches its content — activation must NOT rewrite honest time.
        let donor_time = unix_now() + 60;
        let honest_content = "# REQ-002\n\nhonestly stamped\n";
        write(
            &fx.main_dir,
            "docs/backend-requirements/REQ-002_honest.md",
            honest_content,
        );
        {
            use crate::sync::edit_clocks::{
                ledger_file_name, value_hash, ClockEntry, ClockLedger, CLOCKS_DIR, FILE_KEY,
            };
            let rel = "docs/backend-requirements/REQ-002_honest.md";
            let mut l = ClockLedger::new(rel);
            l.entries.insert(
                FILE_KEY.to_string(),
                ClockEntry {
                    h: value_hash(honest_content.as_bytes()),
                    t: donor_time,
                    src: "honestpast".to_string(),
                    del: false,
                },
            );
            let clock_rel = format!("{}/{}", CLOCKS_DIR, ledger_file_name(rel));
            // Only the fetched helper tip holds these two honest ledgers.
            // The union needs no new stamps but dev still needs their bytes.
            let mut rows = ClockLedger::new("docs/todo.md");
            crate::sync::clock_stamp::stamp_file_baseline(
                kind_for_path("docs/todo.md").unwrap(),
                &todo(&["T-000001", "T-000002"]),
                &mut rows,
                donor_time,
                "honestpast",
            );
            let changes = vec![
                FileChange {
                    rel_path: clock_rel.into(),
                    content: Some(FileContent::Bytes(l.serialize().unwrap().into_bytes())),
                },
                FileChange {
                    rel_path: CLOCK_REL.into(),
                    content: Some(FileContent::Bytes(rows.serialize().unwrap().into_bytes())),
                },
            ];
            let parent = fx.remote_rev("helper-dev").unwrap();
            g(&fx.main_dir, &["fetch", "-q", "origin"]);
            let packed = git_sync::commit_files_onto_rev(
                &gb(),
                &fx.main_dir,
                &parent,
                &changes,
                "helper evidence",
                "helper",
                "h@example.com",
            )
            .unwrap()
            .unwrap();
            g(
                &fx.main_dir,
                &[
                    "push",
                    "-q",
                    "origin",
                    &format!("{packed}:refs/heads/helper-dev"),
                ],
            );
        }
        g(
            &fx.main_dir,
            &[
                "add",
                ".sdh/app-versions",
                "docs/todo.md",
                "docs/backend-requirements",
            ],
        );
        g(&fx.main_dir, &["commit", "-q", "-m", "versions"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        let gate = fixture_gate(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(gate.ready, "blockers: {:?}", gate.blockers);
        let structure = get_repo_structure(&fx.main_db, Some(&gb()), fx.main_repo)
            .unwrap()
            .unwrap();
        assert!(!clock_migration_allowed(
            &gb(),
            &fx.main_dir,
            "origin/dev",
            &structure
        ));
        // Activate.
        let out = fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(out.commit.is_some());
        // The protocol file rides dev now.
        let protocol = g(&fx.main_dir, &["show", "dev:.sdh/protocol.json"]);
        let ack_clock = format!(
            "{}/{}",
            crate::sync::edit_clocks::CLOCKS_DIR,
            crate::sync::edit_clocks::ledger_file_name(ack)
        );
        assert!(git_sync::blob_sha_at(&gb(), &fx.main_dir, "dev", ack)
            .unwrap()
            .is_some());
        assert!(
            git_sync::blob_sha_at(&gb(), &fx.main_dir, "dev", &ack_clock)
                .unwrap()
                .is_none()
        );
        assert!(protocol.contains("\"chronology\""), "{}", protocol);
        assert!(protocol.contains("baseline_commit"), "{}", protocol);
        // The ledger of docs/todo.md carries a baseline stamp of its rows.
        let ledger = g(
            &fx.main_dir,
            &["show", "dev:.sdh/edit-clocks/docs--todo.md.json"],
        );
        assert!(ledger.contains("T-"), "ledger has row stamps: {}", ledger);
        assert!(ledger.contains("__structure__"), "{}", ledger);
        assert!(
            ledger.contains("honestpast"),
            "helper-only row stamp was replaced"
        );
        // Whole-file artifacts: the ledger-less one got a baseline file-key
        // stamp of its content hash...
        let fresh_clock = g(
            &fx.main_dir,
            &[
                "show",
                "dev:.sdh/edit-clocks/docs--backend-requirements--REQ-001_fresh.md.json",
            ],
        );
        assert!(fresh_clock.contains("\"file\""), "{}", fresh_clock);
        assert!(!fresh_clock.is_empty());
        {
            use crate::sync::edit_clocks::{value_hash, ClockLedger, FILE_KEY};
            let l = ClockLedger::parse(fresh_clock.as_bytes(), "x").unwrap();
            let e = l.get(FILE_KEY).expect("file key");
            assert!(!e.del);
            assert_eq!(
                e.h,
                value_hash("# REQ-001\n\nfresh artifact\n".as_bytes()),
                "the baseline stamps the dev content hash"
            );
        }
        // ...and the honestly stamped one kept its original early time —
        // activation never rewrites honest stamps.
        let honest_clock = g(
            &fx.main_dir,
            &[
                "show",
                "dev:.sdh/edit-clocks/docs--backend-requirements--REQ-002_honest.md.json",
            ],
        );
        {
            use crate::sync::edit_clocks::{ClockLedger, FILE_KEY};
            let l = ClockLedger::parse(honest_clock.as_bytes(), "x").unwrap();
            let e = l.get(FILE_KEY).expect("file key");
            assert_eq!(e.t, donor_time, "honest stamp preserved: {:?}", e);
            assert_eq!(e.src, "honestpast");
        }
        // The gate now reports active.
        let gate = fixture_gate(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(gate.active, "activation visible through the refs");
        assert!(!gate.ready);
        // A second activation creates no new baseline.
        assert!(
            fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo)
                .unwrap()
                .commit
                .is_none()
        );

        let out = fx.sync_main();
        let owner_marker = fx.remote_file("dev", PROTOCOL_PATH).unwrap();
        assert_eq!(
            fx.remote_file("helper-dev", PROTOCOL_PATH).as_deref(),
            Some(owner_marker.as_str()),
            "{:?}",
            out.issues
        );
        let clock = ".sdh/edit-clocks/docs--backend-requirements--REQ-001_fresh.md.json";
        assert_eq!(
            fx.remote_file("helper-dev", clock),
            fx.remote_file("dev", clock)
        );
        fx.sync_helper();
        assert_eq!(
            fs::read_to_string(fx.helper_dir.join(PROTOCOL_PATH))
                .unwrap()
                .trim(),
            owner_marker.trim()
        );
        // A contributor's worktree edit must neither replace the owner's
        // marker on dev nor feed back into their own published branch.
        write(&fx.helper_dir, PROTOCOL_PATH, "not an activation");
        fx.sync_helper();
        for b in ["helper-dev", "dev"] {
            assert_eq!(
                fx.remote_file(b, PROTOCOL_PATH).as_deref(),
                Some(owner_marker.as_str())
            );
        }
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn corrupt_protocol_on_either_input_halts_before_fast_forward() {
        use crate::sync::edit_clocks::render_protocol;
        let fx = two_installs();
        let d = &fx.main_dir;
        fx.enable_main();
        write(
            d,
            PROTOCOL_PATH,
            &render_protocol("2026-11-27T10:00:00Z", "abc"),
        );
        g(d, &["add", "-f", PROTOCOL_PATH]);
        g(d, &["commit", "-qm", "active"]);
        let valid = g(d, &["rev-parse", "HEAD"]);
        assert!(protocol_active_in(&gb(), d, &["HEAD^", &valid]).unwrap());
        let invalid = git_sync::commit_files_onto_rev(
            &gb(),
            d,
            &valid,
            &[FileChange {
                rel_path: PROTOCOL_PATH.into(),
                content: Some(FileContent::Bytes(b"{broken".to_vec())),
            }],
            "corrupt protocol",
            "test",
            "test@example.com",
        )
        .unwrap()
        .unwrap();
        g(
            d,
            &["push", "-q", "origin", &format!("{invalid}:refs/heads/dev")],
        );
        for pair in [[&valid, &invalid], [&invalid, &valid], [&invalid, &invalid]] {
            assert!(protocol_active_in(&gb(), d, &[pair[0], pair[1]])
                .unwrap_err()
                .contains(PROTOCOL_PATH));
        }
        assert!(protocol_active_in(&gb(), d, &["no-such-commit"]).is_err());
        let out = fx.sync_main();
        assert!(
            out.issues
                .iter()
                .any(|i| i.target.as_deref() == Some(PROTOCOL_PATH)),
            "{:?}",
            out.issues
        );
        assert_eq!(g(d, &["rev-parse", "HEAD"]), valid);
        assert_eq!(fx.remote_rev("dev").as_deref(), Some(invalid.as_str()));
        assert!(fixture_gate(&fx.main_db, &gb(), fx.main_repo).is_err());
    }

    /// T-000272/273: the REQ-018 fixture — the existence ping-pong the
    /// lensa_code_server archaeology documented (30 delete/re-add rounds
    /// between two machines) must not reoccur post-activation. The helper
    /// authors a file, the owner deletes it at closure, the helper keeps
    /// its stale copy — and the fleet converges: no republication, the
    /// deletion reaches every branch, the passes fall silent.
    #[test]
    #[ignore = "spawns git: very slow on Windows (8 full sync passes); run with --include-ignored (CI does)"]
    fn req018_existence_pingpong_does_not_reoccur() {
        const REQ: &str = "docs/backend-requirements/REQ-999_pingpong.md";
        let fx = two_installs();
        fx.make_participant_via_syncs();
        // Upgrade the fleet and activate — the same path the activation
        // test walks.
        for login in ["owner", "helper"] {
            write(
                &fx.main_dir,
                &format!(".sdh/app-versions/{}.json", login),
                "{\"app_version\":\"1.25.0\"}\n",
            );
        }
        g(&fx.main_dir, &["add", ".sdh/app-versions"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "versions"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo).unwrap();
        fx.sync_helper();

        // Step 1: the helper authors the file — it publishes to dev.
        write(&fx.helper_dir, REQ, "the request body\n");
        fx.sync_helper();
        fx.sync_main();
        assert!(
            git_sync::blob_sha_at(&gb(), &fx.main_dir, "dev", REQ)
                .unwrap()
                .is_some(),
            "the file publishes pre-deletion"
        );

        // Step 2: the owner deletes it at closure — the tombstone stamps
        // in the same commit as the deletion.
        std::fs::remove_file(fx.main_dir.join(REQ)).unwrap();
        fx.sync_main();
        assert!(
            git_sync::blob_sha_at(&gb(), &fx.main_dir, "dev", REQ)
                .unwrap()
                .is_none(),
            "the deletion lands in dev"
        );

        // Step 3: the helper still holds the stale copy — the ping-pong
        // condition exactly. Its publish pass must hold the copy back.
        assert!(
            fx.helper_dir.join(REQ).exists(),
            "the fixture premise: the helper never saw the deletion"
        );
        fx.sync_helper();
        fx.sync_main();
        assert!(
            git_sync::blob_sha_at(&gb(), &fx.main_dir, "dev", REQ)
                .unwrap()
                .is_none(),
            "the stale copy must not republish — the oscillation is dead"
        );

        // Step 4: the deletion propagates into the helper's own branch —
        // the channel whose absence littered REQ-065 forever.
        fx.sync_main();
        assert!(
            git_sync::blob_sha_at(&gb(), &fx.main_dir, "helper-dev", REQ)
                .unwrap()
                .is_none(),
            "the deletion reaches the participant branch"
        );

        // Step 5: the helper's next pass merges its branch — the stale
        // copy leaves the work tree.
        fx.sync_helper();
        assert!(
            !fx.helper_dir.join(REQ).exists(),
            "the stale copy leaves the helper's work tree through the merge"
        );

        // Step 6: quiescence — passes with nothing to say say nothing.
        let count = |dir: &Path, rev: &str| -> String { g(dir, &["rev-list", "--count", rev]) };
        let before = count(&fx.main_dir, "dev");
        fx.sync_main();
        fx.sync_helper();
        fx.sync_main();
        let after = count(&fx.main_dir, "dev");
        assert_eq!(before, after, "converged means silent");
    }

    #[test]
    fn the_driver_merge_reads_clocks_from_the_refs() {
        use crate::sync::clock_stamp::stamp_file_delta;
        use crate::sync::edit_clocks::ClockLedger;
        use crate::sync::merge_by_id::SharedFileKind;
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        let base = todo(&["T-000001"]);
        write(d, "docs/todo.md", &base);
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "base"]);
        g(d, &["checkout", "-q", "-b", "other"]);
        let theirs = base.replace("| open |", "| done |");
        write(d, "docs/todo.md", &theirs);
        let mut lth = ClockLedger::new("docs/todo.md");
        stamp_file_delta(
            SharedFileKind::Todo,
            &base,
            &theirs,
            &mut lth,
            200,
            "src-theirs",
        );
        write(d, CLOCK_REL, &lth.serialize().unwrap());
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "theirs done"]);
        g(d, &["checkout", "-q", "dev"]);
        let ours = base.replace("| open |", "| review |");
        write(d, "docs/todo.md", &ours);
        let mut lou = ClockLedger::new("docs/todo.md");
        stamp_file_delta(
            SharedFileKind::Todo,
            &base,
            &ours,
            &mut lou,
            100,
            "src-ours",
        );
        write(d, CLOCK_REL, &lou.serialize().unwrap());
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "ours review"]);
        let (merged, _diags) = merge_shared_with_history_clocked(
            &gb(),
            d,
            "docs/todo.md",
            base.as_bytes(),
            ours.as_bytes(),
            theirs.as_bytes(),
            "HEAD",
            "other",
        )
        .unwrap();
        assert!(
            merged.contains("| done |"),
            "their later stamp:
{}",
            merged
        );
        assert!(!merged.contains("| review |"));
    }

    /// Base holds the marker; we deleted it; the remote deleted and re-added
    /// the same bytes. ort's endpoint diff reads "theirs == base" and lets
    /// our deletion win — the post-merge adoption must still land the
    /// remote's re-add in the worktree (the `.ack` re-drop lane, T-000245).
    #[test]
    fn a_remote_re_add_hidden_by_an_equal_endpoint_is_adopted_by_the_merge() {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        legacy_ack_clock(d, "docs/InOutBox/inbox/ms/A.md.ack/helper", true);
        write(d, "docs/InOutBox/inbox/ms/A.md", "v2\n");
        write(d, "docs/InOutBox/inbox/ms/A.md.ack/helper", "");
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "base"]);
        g(d, &["checkout", "-q", "-b", "rtmp"]);
        g(d, &["rm", "-rq", "docs/InOutBox/inbox/ms/A.md.ack"]);
        g(d, &["commit", "-q", "-m", "remote delete"]);
        write(d, "docs/InOutBox/inbox/ms/A.md.ack/helper", "");
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "remote re-add"]);
        let remote = g(d, &["rev-parse", "HEAD"]);
        g(d, &["checkout", "-q", "dev"]);
        g(d, &["rm", "-rq", "docs/InOutBox/inbox/ms/A.md.ack"]);
        g(d, &["commit", "-q", "-m", "our delete"]);
        g(d, &["update-ref", "refs/remotes/origin/dev", &remote]);
        let spec = vec!["docs/InOutBox/".to_string()];
        let ff = ff_current(
            &gb(),
            d,
            "origin/dev",
            &spec,
            Role::Main,
            "Owner",
            "dev",
            true,
            false,
            None,
        )
        .unwrap();
        assert!(matches!(ff, FfResult::Merged));
        assert!(d.join("docs/InOutBox/inbox/ms/A.md.ack/helper").is_file());
    }

    /// Same graph without the remote's re-add: the file at the remote tip is
    /// the base version we retracted — the merge must NOT adopt it back.
    #[test]
    fn a_merge_does_not_adopt_a_remote_copy_we_retracted() {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        legacy_ack_clock(d, "docs/InOutBox/inbox/ms/A.md.ack/helper", false);
        write(d, "docs/InOutBox/inbox/ms/A.md", "v2\n");
        write(d, "docs/InOutBox/inbox/ms/A.md.ack/helper", "");
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "base"]);
        g(d, &["checkout", "-q", "-b", "rtmp"]);
        let rel = "docs/InOutBox/inbox/ms/B.md";
        let bytes = "unrelated\n";
        write(d, rel, bytes);
        let mut ledger = crate::sync::edit_clocks::ClockLedger::new(rel);
        crate::sync::clock_stamp::stamp_whole_file_change(
            None,
            Some(bytes.as_bytes()),
            &mut ledger,
            200,
            "remote",
        );
        write(
            d,
            &crate::sync::edit_clocks::ledger_path(rel),
            &ledger.serialize().unwrap(),
        );
        g(d, &["add", "-A"]);
        g(d, &["commit", "-q", "-m", "remote work elsewhere"]);
        let remote = g(d, &["rev-parse", "HEAD"]);
        g(d, &["checkout", "-q", "dev"]);
        g(d, &["rm", "-rq", "docs/InOutBox/inbox/ms/A.md.ack"]);
        g(d, &["commit", "-q", "-m", "our delete"]);
        g(d, &["update-ref", "refs/remotes/origin/dev", &remote]);
        let spec = vec!["docs/InOutBox/".to_string()];
        let ff = ff_current(
            &gb(),
            d,
            "origin/dev",
            &spec,
            Role::Main,
            "Owner",
            "dev",
            true,
            false,
            None,
        )
        .unwrap();
        assert!(matches!(ff, FfResult::Merged));
        assert!(!d.join("docs/InOutBox/inbox/ms/A.md.ack/helper").exists());
        assert!(d.join("docs/InOutBox/inbox/ms/B.md").is_file());
    }

    #[test]
    fn one_unreadable_old_version_does_not_spoil_the_per_row_base() {
        let s0 = todo(&["T-000001", "T-000002"]);
        let k = todo(&["T-000002"]);
        let got = plumb_lineages(&["<binary>", &s0, &k, &s0, &k], &[&s0, &k, &s0]);
        assert!(!got.contains("T-000001"), "resurrected:\n{}", got);
        assert!(got.contains("T-000002"));
    }

    #[test]
    fn a_repeating_history_keeps_a_byte_identical_row_we_re_added() {
        // Our history is one re-add past the branch's tip (S0 again, same bytes
        // as the first time): the row is ours to add back, not a deletion.
        let s0 = todo(&["T-000001", "T-000002"]);
        let k = todo(&["T-000002"]);
        let got = plumb_lineages(&[&k, &s0, &k, &s0], &[&k, &s0, &k]);
        assert!(got.contains("T-000001"), "re-added row lost:\n{}", got);
        assert!(got.contains("T-000002"));
    }

    /// T-000245: both histories held `rel` once (same bytes) and `other`
    /// dropped it — the shape an `.ack/<key>` marker leaves after a revision
    /// reset. `saw_deletion` merges the deletion into HEAD first (the merge
    /// base then lacks the file) and re-creates it in the work tree; `false`
    /// keeps the marker tracked on HEAD (this checkout never saw the reset).
    fn plumb_recreated_file(saw_deletion: bool) -> Option<String> {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        let rel = "docs/InOutBox/inbox/ms/ANNOUNCE-001_x.md.ack/helper";
        legacy_ack_clock(d, rel, saw_deletion);
        write(d, rel, "");
        g(d, &["add", rel, ".sdh"]);
        g(d, &["commit", "-q", "-m", "v1 ack"]);
        if saw_deletion {
            // The reset is an ancestor of HEAD: dev deleted the file before
            // `other` branched off, so the merge base holds no copy of it.
            g(d, &["rm", "-q", rel]);
            g(d, &["commit", "-q", "-m", "reset"]);
            g(d, &["checkout", "-q", "-b", "other"]);
            g(d, &["checkout", "-q", "dev"]);
            write(d, rel, "");
        } else {
            // The stale case: `other` deleted the file while this checkout
            // still tracks the old copy — its bytes equal the merge base's.
            g(d, &["checkout", "-q", "-b", "other"]);
            g(d, &["rm", "-q", rel]);
            g(d, &["commit", "-q", "-m", "reset"]);
            g(d, &["checkout", "-q", "dev"]);
        }
        let spec = vec!["docs/InOutBox".to_string()];
        plumb_into_branch(&gb(), d, "other", &spec, "me", &[], &None, &mut Vec::new()).unwrap();
        if g(d, &["ls-tree", "--name-only", "other", "--", rel]).is_empty() {
            None
        } else {
            Some(g(d, &["show", &format!("other:{}", rel)]))
        }
    }

    /// A v1.25.0 writer can leave file-level evidence for an ack. Exercise
    /// the actual active protocol and an entry contradicting revision history.
    fn legacy_ack_clock(d: &Path, path: &str, deleted: bool) {
        use crate::sync::edit_clocks::{
            ledger_file_name, render_protocol, value_hash, ClockEntry, ClockLedger, CLOCKS_DIR,
            FILE_KEY,
        };
        write(
            d,
            ".sdh/protocol.json",
            &render_protocol("2026-11-27T00:00:00Z", "abc"),
        );
        let mut ledger = ClockLedger::new(path);
        ledger.stamp(
            FILE_KEY,
            ClockEntry {
                t: 100,
                src: "legacy".into(),
                del: deleted,
                h: if deleted {
                    String::new()
                } else {
                    value_hash(b"")
                },
            },
        );
        write(
            d,
            &format!("{CLOCKS_DIR}/{}", ledger_file_name(path)),
            &ledger.serialize().unwrap(),
        );
    }

    #[test]
    fn a_byte_identical_file_recreated_after_its_deletion_republishes() {
        // The deletion is an ancestor of HEAD — the file is absent at the
        // merge base — so identical bytes mean fresh intent, not a stale
        // copy: without this a re-acknowledgement can never leave the install.
        assert_eq!(plumb_recreated_file(true).as_deref(), Some(""));
    }

    #[test]
    fn a_still_tracked_copy_the_branch_deleted_stays_deleted() {
        // Same bytes, but the file is still at the merge base: this checkout
        // never saw the deletion — the branch's deletion wins.
        assert_eq!(plumb_recreated_file(false), None);
    }

    fn done_md(ids: &[&str]) -> String {
        let mut s = String::from("## 2026-10-20\n\n");
        for id in ids {
            s.push_str(&format!("- {} | task {} | v1.0.0\n", id, id));
        }
        s
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_task_moved_to_done_stays_moved_and_nothing_resurrects() {
        let fx = two_installs();
        fx.make_participant();
        // The helper's task reaches origin's dev and helper-dev.
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
        fx.sync_helper();
        fx.sync_main(); // dev fast-forwards; main gets its copy of helper-dev
                        // The owner adds a task; it is plumbed into helper-dev.
        write(
            &fx.main_dir,
            "docs/todo.md",
            &todo(&["T-000001", "T-500000"]),
        );
        fx.sync_main();
        assert!(fx
            .remote_file("helper-dev", "docs/todo.md")
            .unwrap()
            .contains("T-000001"));
        fx.sync_helper(); // fast-forwards onto it

        // The owner finishes T-000001: it leaves todo and enters done.
        write(&fx.main_dir, "docs/todo.md", &todo(&["T-500000"]));
        write(&fx.main_dir, "docs/done.md", &done_md(&["T-000001"]));
        fx.sync_main();
        for branch in ["dev", "helper-dev"] {
            let t = fx.remote_file(branch, "docs/todo.md").unwrap();
            assert!(
                !t.contains("T-000001"),
                "{} todo resurrected it:\n{}",
                branch,
                t
            );
            assert!(
                fx.remote_file(branch, "docs/done.md")
                    .unwrap()
                    .contains("T-000001"),
                "{} lacks it in done",
                branch
            );
        }

        // The helper still has the stale todo and adds a row of its own; its
        // sync must neither bring T-000001 back to dev nor lose the new row.
        let stale = fs::read_to_string(fx.helper_dir.join("docs/todo.md")).unwrap();
        assert!(stale.contains("T-000001"));
        write(
            &fx.helper_dir,
            "docs/todo.md",
            &format!("{}{}", stale, task("T-500001")),
        );
        fx.sync_helper();
        let dev_todo = fx.remote_file("dev", "docs/todo.md").unwrap();
        assert!(
            dev_todo.contains("T-500001"),
            "the new row arrives:\n{}",
            dev_todo
        );
        assert!(
            !dev_todo.contains("T-000001"),
            "no resurrection:\n{}",
            dev_todo
        );

        // And the owner's next sync does not bounce it back either.
        fx.sync_main();
        for branch in ["dev", "helper-dev"] {
            let t = fx.remote_file(branch, "docs/todo.md").unwrap();
            assert!(
                !t.contains("T-000001"),
                "{} after the owner's sync:\n{}",
                branch,
                t
            );
            assert!(
                t.contains("T-500001"),
                "{} lost the new row:\n{}",
                branch,
                t
            );
            assert!(fx
                .remote_file(branch, "docs/done.md")
                .unwrap()
                .contains("T-000001"));
        }
        let mine = fs::read_to_string(fx.main_dir.join("docs/todo.md")).unwrap();
        assert!(!mine.contains("T-000001") && mine.contains("T-500001"));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_first_sync_with_a_dirty_bugs_file_keeps_the_local_work() {
        let fx = two_installs();
        fx.make_participant();
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        owner_bug(&fx, 1, "original", "created", 0);
        crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
        fx.sync_main();
        // The helper gets HEAD by hand, so its first shared sync meets a
        // migrated repo whose HEAD has the file.
        g(&fx.helper_dir, &["fetch", "-q", "origin"]);
        g(
            &fx.helper_dir,
            &["merge", "-q", "--ff-only", "origin/helper-dev"],
        );
        fx.helper_db
            .set_bugs_migrated_at(fx.helper_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        // Uncommitted UI work: an edit of the owner's bug and a new bug.
        let hb = fx
            .helper_db
            .insert_bug(
                fx.helper_repo,
                1,
                "2026-10-01T00:00:00Z",
                "ui edited",
                "major",
                "logic",
                "created",
                0,
                None,
                None,
            )
            .unwrap();
        fx.helper_db
            .insert_bug_event(hb.id, "created", None, Some("created"), &hb.created_at)
            .unwrap();
        let new = fx
            .helper_db
            .insert_bug(
                fx.helper_repo,
                500000,
                "2026-10-02T00:00:00Z",
                "ui created",
                "minor",
                "other",
                "created",
                0,
                None,
                None,
            )
            .unwrap();
        fx.helper_db
            .insert_bug_event(new.id, "created", None, Some("created"), &new.created_at)
            .unwrap();
        crate::sync::bugs::regenerate_bugs_md(&fx.helper_db, fx.helper_repo).unwrap();

        fx.sync_helper();
        let got = |id: &str| {
            fx.helper_db
                .get_bug_by_display_id(fx.helper_repo, id)
                .unwrap()
                .unwrap()
        };
        assert_eq!(got("B-000001").description, "ui edited");
        assert_eq!(got("B-500000").description, "ui created");
        let imp = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
        assert!(
            imp.blobs.contains_key("docs/bug-reports.md"),
            "HEAD is recorded as the baseline"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn refused_rows_are_reported_and_hold_the_reconcile_back_for_one_pass() {
        let fx = two_installs();
        fx.make_participant();
        fx.main_db
            .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
            .unwrap();
        owner_bug(&fx, 1, "fine", "created", 0);
        crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
        fx.sync_main();

        g(&fx.helper_dir, &["fetch", "-q", "origin"]);
        let wt = fx._tmp.path().join("wt2");
        g(
            &fx.helper_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "tmpdev2",
                wt.to_str().unwrap(),
                "origin/dev",
            ],
        );
        let text = fs::read_to_string(wt.join("docs/bug-reports.md")).unwrap()
            + "- B-500001 | 2026-10-03 | good | major | logic | created | 0 |\n"
            + "- B-500002 | 2026-10-03 | bad | huge | logic | created | 0 |\n";
        write(&wt, "docs/bug-reports.md", &text);
        g(&wt, &["add", "docs/bug-reports.md"]);
        g(
            &wt,
            &[
                "commit",
                "-q",
                "-m",
                "chore(sdh-sync): sync shared files\n\nSDH-Participant: helper",
            ],
        );
        g(&wt, &["push", "-q", "origin", "tmpdev2:dev"]);

        let out = fx.sync_main();
        assert!(
            codes(&out).contains(&Code::ManagedFileFailed),
            "reported: {:?}",
            out.issues
        );
        let detail = out
            .issues
            .iter()
            .find_map(|i| i.detail.clone())
            .unwrap_or_default();
        assert!(detail.contains("B-500002"), "{}", detail);
        let main = |id: &str| fx.main_db.get_bug_by_display_id(fx.main_repo, id).unwrap();
        assert!(main("B-500001").is_some(), "the good row is imported");
        assert!(main("B-500002").is_none());
        // The reconcile was held back: the incoming file is not rewritten yet.
        let file = fs::read_to_string(fx.main_dir.join("docs/bug-reports.md")).unwrap();
        assert!(file.contains("B-500002"));
        // The same problem is not reported again, and the next pass reconciles.
        let again = fx.sync_main();
        assert!(!codes(&again).contains(&Code::ManagedFileFailed));
        let file = fs::read_to_string(fx.main_dir.join("docs/bug-reports.md")).unwrap();
        assert!(!file.contains("B-500002"));
    }

    // ----- T-000244: markers leave the shared branches as deletions only -----

    /// A commit this app could have made itself: the sync subject, the
    /// participant trailer and the SDH author, so a recipient branch still reads
    /// as holding nothing but our own sync commits.
    fn commit_as_sdh(dir: &Path, login: &str) {
        g(dir, &["add", "-A", "."]);
        g(
            dir,
            &[
                "-c",
                "user.name=Solo Dev Hub",
                "-c",
                "user.email=noreply@solodevhub.app",
                "commit",
                "-q",
                "-m",
                &format!(
                    "chore(sdh-sync): sync shared files\n\nShared project files merged and synced by Solo Dev Hub.\n\nSDH-Participant: {}",
                    login
                ),
            ],
        );
    }

    /// The marker files a branch still tracks in the bare remote.
    fn remote_markers(fx: &TwoInstalls, branch: &str) -> Vec<String> {
        use std::process::Command;
        let out = Command::new("git")
            .args([
                "ls-tree",
                "-r",
                "--name-only",
                branch,
                "--",
                "docs/sdh_skills/",
            ])
            .current_dir(&fx.origin)
            .output()
            .unwrap()
            .stdout;
        String::from_utf8_lossy(&out)
            .lines()
            .filter(|l| l.ends_with(".approved") || l.ends_with(".conflict"))
            .map(|l| l.to_string())
            .collect()
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn main_delivers_a_marker_deletion_from_his_current_branch() {
        let fx = two_installs();
        fx.make_participant();
        // The owner's agent committed the marker together with the rule edit.
        write(&fx.main_dir, "docs/sdh_skills/sdh-alpha.md", "ALPHA\n");
        write(
            &fx.main_dir,
            "docs/sdh_skills/sdh-alpha.md.approved",
            "approved in chat\n",
        );
        g(&fx.main_dir, &["add", "-A", "."]);
        g(&fx.main_dir, &["commit", "-q", "-m", "edit + marker"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        // The refresh sweep staged the deletion; nothing else is left to commit.
        g(
            &fx.main_dir,
            &[
                "rm",
                "-q",
                "--cached",
                "docs/sdh_skills/sdh-alpha.md.approved",
            ],
        );

        let out = fx.sync_main();

        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(
            remote_markers(&fx, "dev").is_empty(),
            "the deletion reached the bare remote"
        );
        assert_eq!(
            fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md")
                .as_deref(),
            Some("ALPHA\n"),
            "the rule copy still travels"
        );
        assert_eq!(
            fs::read_to_string(fx.main_dir.join("docs/sdh_skills/sdh-alpha.md.approved")).unwrap(),
            "approved in chat\n",
            "the live marker is kept byte-for-byte"
        );
        // Nothing about the marker is left staged: the delivered deletion is
        // not a permanent `git status` line, and the live file is now simply
        // untracked.
        let status = g(&fx.main_dir, &["status", "--porcelain"]);
        assert!(
            !status
                .lines()
                .any(|l| l.starts_with('D') && l.contains(".approved")),
            "no staged marker deletion is left: {}",
            status
        );
        assert!(
            status.contains("?? docs/sdh_skills/sdh-alpha.md.approved"),
            "{}",
            status
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn main_never_adds_a_marker_not_even_a_modified_one() {
        let fx = two_installs();
        fx.make_participant();
        write(&fx.main_dir, "docs/sdh_skills/sdh-alpha.md", "ALPHA\n");
        write(
            &fx.main_dir,
            "docs/sdh_skills/sdh-alpha.md.approved",
            "approved\n",
        );
        g(&fx.main_dir, &["add", "-A", "."]);
        g(&fx.main_dir, &["commit", "-q", "-m", "edit + marker"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        // A live marker of another rule, and the tracked one rewritten.
        write(
            &fx.main_dir,
            "docs/sdh_skills/sdh-beta.md.approved",
            "approved\n",
        );
        fs::write(
            fx.main_dir.join("docs/sdh_skills/sdh-alpha.md.approved"),
            "MODIFIED\n",
        )
        .unwrap();

        let out = fx.sync_main();

        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(remote_markers(&fx, "dev").is_empty(), "nothing was added");
        assert!(
            fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md")
                .is_some(),
            "the copy itself still travels"
        );
        assert_eq!(
            fs::read_to_string(fx.main_dir.join("docs/sdh_skills/sdh-alpha.md.approved")).unwrap(),
            "MODIFIED\n",
            "the local marker keeps its new text"
        );
        assert!(fx
            .main_dir
            .join("docs/sdh_skills/sdh-beta.md.approved")
            .exists());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn main_plumbs_a_marker_deletion_into_a_participants_branch() {
        let fx = two_installs();
        fx.make_participant();
        // The helper's branch carries a marker committed by a sync-shaped
        // commit; the helper's own sync swept it out of its index.
        write(&fx.helper_dir, "docs/sdh_skills/sdh-alpha.md", "ALPHA\n");
        write(
            &fx.helper_dir,
            "docs/sdh_skills/sdh-alpha.md.approved",
            "approved\n",
        );
        commit_as_sdh(&fx.helper_dir, "helper");
        g(&fx.helper_dir, &["push", "-q", "origin", "helper-dev"]);
        g(
            &fx.helper_dir,
            &[
                "rm",
                "-q",
                "--cached",
                "docs/sdh_skills/sdh-alpha.md.approved",
            ],
        );

        let out = fx.sync_main();

        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(
            remote_markers(&fx, "helper-dev").is_empty(),
            "the plumbed deletion reached the participant's branch"
        );
        assert!(
            fx.remote_file("helper-dev", "docs/sdh_skills/sdh-alpha.md")
                .is_some(),
            "the rule copy is not deleted with it"
        );
        assert_eq!(
            fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md"),
            None,
            "the owner never publishes a rule copy he does not have"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn contributor_delivers_a_marker_deletion_without_any_shared_content() {
        let fx = two_installs();
        fx.make_participant();
        // A contributor's checkout has no shared content at all: only the
        // deletion can travel, and it must — a branch may not keep a marker.
        write(
            &fx.helper_dir,
            "docs/sdh_skills/sdh-alpha.md.approved",
            "approved\n",
        );
        commit_as_sdh(&fx.helper_dir, "helper");
        g(&fx.helper_dir, &["push", "-q", "origin", "helper-dev"]);
        g(
            &fx.helper_dir,
            &[
                "rm",
                "-q",
                "--cached",
                "docs/sdh_skills/sdh-alpha.md.approved",
            ],
        );

        let out = fx.sync_helper();

        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(remote_markers(&fx, "helper-dev").is_empty());
        assert_eq!(
            fx.remote_file("helper-dev", "docs/sdh_skills/sdh-alpha.md"),
            None,
            "a contributor still publishes no rule copies"
        );
        assert!(
            fx.helper_dir
                .join("docs/sdh_skills/sdh-alpha.md.approved")
                .exists(),
            "the local marker survives the delivery"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn pending_helper_plumbs_a_marker_deletion_out_of_mains_dev() {
        let fx = two_installs();
        fx.enable_main();
        // The owner's agent committed a marker into dev before the helper joined.
        write(&fx.main_dir, "docs/sdh_skills/sdh-alpha.md", "ALPHA\n");
        write(
            &fx.main_dir,
            "docs/sdh_skills/sdh-alpha.md.conflict",
            "# Hand-back not taken: conflict\n",
        );
        g(&fx.main_dir, &["add", "-A", "."]);
        g(
            &fx.main_dir,
            &["commit", "-q", "-m", "reason file committed"],
        );
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);

        let out = fx.sync_helper();

        // A pending helper always reports its pending status; that is the only
        // issue of this pass.
        assert_eq!(
            codes(&out),
            vec![Code::SharedPendingApproval],
            "{:?}",
            out.issues
        );
        assert!(
            remote_markers(&fx, "dev").is_empty(),
            "the pending helper's sync removed the marker from dev"
        );
        assert!(
            fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md")
                .is_some(),
            "the copy stays"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_marker_deletion_keeps_the_sync_commit_shape_of_the_branch() {
        let fx = two_installs();
        fx.make_participant();
        write(&fx.main_dir, "docs/sdh_skills/sdh-alpha.md", "ALPHA\n");
        write(
            &fx.main_dir,
            "docs/sdh_skills/sdh-alpha.md.approved",
            "approved\n",
        );
        g(&fx.main_dir, &["add", "-A", "."]);
        g(&fx.main_dir, &["commit", "-q", "-m", "edit + marker"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        g(
            &fx.main_dir,
            &[
                "rm",
                "-q",
                "--cached",
                "docs/sdh_skills/sdh-alpha.md.approved",
            ],
        );
        fx.sync_main();

        // The deletion commit has the sync subject, the SDH author and the
        // participant trailer, and touches shared paths only — so the guard
        // that keeps a recipient branch pushable still accepts the branch.
        let shown = g(
            &fx.main_dir,
            &["show", "-s", "--format=%an%n%ae%n%s", "HEAD"],
        );
        assert!(shown.contains("Solo Dev Hub"), "{}", shown);
        assert!(
            shown.contains("chore(sdh-sync): sync shared files"),
            "{}",
            shown
        );
        assert!(
            g(&fx.main_dir, &["show", "-s", "--format=%b", "HEAD"])
                .contains("SDH-Participant: Owner"),
            "the participant trailer is in the body"
        );
        assert!(
            g(
                &fx.main_dir,
                &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]
            )
            .lines()
            .all(|f| f.starts_with("docs/sdh_skills/") || f.starts_with(APP_VERSIONS_REL_DIR)),
            "the commit touches shared paths only"
        );
        // And the next sync is a no-op that pushes nothing new.
        let before = fx.remote_rev("dev").unwrap();
        let again = fx.sync_main();
        assert!(again.issues.is_empty(), "{:?}", again.issues);
        assert_eq!(fx.remote_rev("dev").unwrap(), before);
    }

    // ----- T-000241: the rule-proposal channel -------------------------------

    /// A rule both installs know — proposal validation refuses unknown
    /// `sdh-*` names.
    fn seed_rule(db: &AppDb) {
        db.upsert_template_file("_global", "skill.sdh-alpha.md.tmpl", "CANON", false)
            .unwrap();
    }

    /// The contributor's atomic create+apply — what `propose_up` commits.
    fn propose(fx: &TwoInstalls, text: &str) {
        fx.helper_db
            .create_rule_proposal_txn(
                fx.helper_repo,
                "sdh-alpha.helper.json",
                "helper",
                "sdh-alpha",
                text,
                "2026-11-08T00:00:00Z",
                None,
                "Owner",
            )
            .unwrap();
    }

    fn proposal_dev_sha(dir: &Path) -> String {
        git_sync::blob_sha_at(
            &gb(),
            dir,
            "refs/heads/dev",
            ".sdh/rule-proposals/sdh-alpha.helper.json",
        )
        .unwrap()
        .expect("the proposal file is on dev")
    }

    fn dev_text(dir: &Path, path: &str) -> Option<String> {
        git_sync::show_file(&gb(), dir, "refs/heads/dev", path)
            .unwrap()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    fn receipt_path(rev: &str) -> String {
        format!(".sdh/rule-decisions/sdh-alpha.helper.{}.json", rev)
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn rule_delivery_resumes_when_origin_has_chronology_but_local_dev_does_not() {
        use crate::commands::rule_proposals::{queue_rule_decision, refresh_catalogs};

        let fx = two_installs();
        let git = gb();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        fx.main_db
            .set_setting("auto_sync_enabled", "false")
            .unwrap();
        if dev_text(&fx.main_dir, ".gitattributes").is_none() {
            write(&fx.main_dir, ".gitattributes", "# original attributes\n");
            g(&fx.main_dir, &["add", ".gitattributes"]);
            g(&fx.main_dir, &["commit", "-qm", "track attributes"]);
            g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        }
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        let rev = proposal_dev_sha(&fx.main_dir);
        refresh_catalogs(&fx.main_db);
        queue_rule_decision(
            &fx.main_db,
            fx.main_repo,
            "sdh-alpha",
            "helper",
            &rev,
            "accept",
        )
        .unwrap();

        let _version = maintenance::fixture_writer_version_guard(HISTORY_REPAIR_MIN_VERSION);
        maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
        maintain_chronology(&fx.main_db, &git, fx.main_repo);
        assert!(
            fx.remote_file("dev", PROTOCOL_PATH).is_some(),
            "{:?}",
            maintenance_status(&fx.main_db, fx.main_repo)
        );
        assert!(dev_text(&fx.main_dir, PROTOCOL_PATH).is_none());
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        let receipt = receipt_path(&rev);
        assert!(fx.remote_file("dev", &receipt).is_none());

        let old = g(&fx.main_dir, &["rev-parse", "HEAD"]);
        let marker = edit_clocks::render_protocol("2026-01-01T00:00:00Z", &old);
        write(&fx.main_dir, PROTOCOL_PATH, &marker);
        let dev = fx.remote_rev("dev").unwrap();
        let attrs = format!(
            "{}\n# incoming attributes\n",
            fx.remote_file("dev", ".gitattributes").unwrap()
        );
        let incoming = git_sync::commit_files_onto_rev(
            &git,
            &fx.main_dir,
            &dev,
            &[FileChange {
                rel_path: ".gitattributes".into(),
                content: Some(FileContent::Bytes(attrs.as_bytes().to_vec())),
            }],
            "update attributes",
            "Test",
            "t@example.com",
        )
        .unwrap()
        .unwrap();
        g(
            &fx.main_dir,
            &[
                "push",
                "-q",
                "origin",
                &format!("{incoming}:refs/heads/dev"),
            ],
        );
        let other_attrs = "# unrelated local attribute edits\n";
        write(&fx.main_dir, ".gitattributes", other_attrs);
        write(&fx.main_dir, "README.md", "unsaved project edit\n");
        let deliver =
            || deliver_rule_proposals(&fx.main_db, &git, &repo, &fx.main_dir, "dev", true).unwrap();
        assert!(
            deliver(),
            "a chronology hold must keep the prepared intent retryable"
        );
        assert_eq!(
            fs::read_to_string(fx.main_dir.join(PROTOCOL_PATH)).unwrap(),
            marker
        );
        assert_eq!(
            fs::read(fx.main_dir.join(".gitattributes")).unwrap(),
            other_attrs.as_bytes()
        );
        assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), old);
        assert!(fx.remote_file("dev", &receipt).is_none());
        write(&fx.main_dir, ".gitattributes", &attrs);

        // The same worker that retries the queue must adopt the verified
        // target and deliver, even with the stale marker and the equivalent
        // incoming attributes present; no project sync or second decision.
        for _ in 0..3 {
            if !deliver() {
                break;
            }
        }
        assert!(dev_text(&fx.main_dir, PROTOCOL_PATH).is_some());
        assert_eq!(
            fs::read(fx.main_dir.join("README.md")).unwrap(),
            b"unsaved project edit\n"
        );
        let common = git_sync::transport::git_path(&git, &fx.main_dir, "--git-common-dir").unwrap();
        assert!(fs::read_dir(common)
            .unwrap()
            .filter_map(Result::ok)
            .any(|item| {
                item.file_name()
                    .to_string_lossy()
                    .starts_with("sdh-activation-retry-")
                    && fs::read(item.path().join(PROTOCOL_PATH))
                        .is_ok_and(|bytes| bytes == marker.as_bytes())
                    && fs::read(item.path().join(".gitattributes"))
                        .is_ok_and(|bytes| bytes == attrs.as_bytes())
            }));
        assert!(fx.remote_file("dev", &receipt).is_some());
        assert_eq!(
            fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md")
                .as_deref(),
            Some("PROPOSED")
        );
        let published = fx.remote_rev("dev").unwrap();
        let (_, ledger) =
            pinned_mirror_file(&git, &fx.origin, &published, "docs/sdh_skills/sdh-alpha.md")
                .unwrap();
        assert!(
            ledger.is_some(),
            "the published rule must carry its edit clock"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_contributor_proposal_reaches_dev_and_the_owner_lists_it() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        // The upload rode the dev branch to origin.
        let remote = fx
            .remote_file("dev", ".sdh/rule-proposals/sdh-alpha.helper.json")
            .expect("the proposal reached origin/dev");
        let wire: crate::models::RuleProposalFile = serde_json::from_str(&remote).unwrap();
        assert_eq!(wire.status, "open");
        assert_eq!(wire.text, "PROPOSED");
        assert_eq!(wire.seq, 1);
        fx.sync_main();
        // The owner records the open version once.
        assert!(fx
            .main_db
            .list_rule_events("sdh-alpha")
            .unwrap()
            .iter()
            .any(|e| e.kind == crate::db::rule_event::PROPOSED));
        // The owner-side list reads it off the local dev tip with its CAS.
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        let list =
            crate::commands::rule_proposals::list_owner_proposals(&fx.main_db, Some(&gb()), &repo)
                .unwrap();
        let p = list
            .iter()
            .find(|v| v.file_name == "sdh-alpha.helper.json")
            .expect("listed");
        assert_eq!(p.status, "open");
        assert_eq!(
            p.rev.as_deref(),
            Some(proposal_dev_sha(&fx.main_dir).as_str())
        );
        assert!(p.resolved_action.is_none());
        // The contributor's list flags the version as on dev AND origin.
        let repo = fx.helper_db.get_repository(fx.helper_repo).unwrap();
        let list = crate::commands::rule_proposals::list_contributor_proposals(
            &fx.helper_db,
            Some(&gb()),
            &repo,
        )
        .unwrap();
        let p = &list[0];
        assert!(p.on_dev, "{:?}", p);
        assert!(p.on_origin, "{:?}", p);
    }

    /// T-000253: the whole pipeline for real — the contributor's agent marks
    /// its edited copy in the shared checkout, the install's collection turns
    /// the marker into a stored proposal, and the transport carries it to the
    /// owner's queue. No direct row insert: the marker is the entry point.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_contributors_marker_becomes_a_proposal_that_reaches_the_owner() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        let skills = fx.helper_dir.join("docs/sdh_skills");
        fs::create_dir_all(&skills).unwrap();
        fs::write(skills.join("sdh-alpha.md"), "PROPOSED").unwrap();
        fs::write(skills.join("sdh-alpha.md.approved"), "").unwrap();

        let report = crate::sync::skills::refresh_rules(
            &fx.helper_db,
            None,
            crate::sync::skills::RenderScope::UptakeOnly,
            None,
        );
        assert_eq!(report.proposed, vec!["sdh-alpha".to_string()]);
        assert!(!skills.join("sdh-alpha.md.approved").exists());
        let rows = fx.helper_db.list_rule_proposals(fx.helper_repo).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file_name, "sdh-alpha.helper.json");
        assert_eq!(rows[0].text, "PROPOSED");

        fx.sync_helper();
        let remote = fx
            .remote_file("dev", ".sdh/rule-proposals/sdh-alpha.helper.json")
            .expect("the proposal reached origin/dev");
        let wire: crate::models::RuleProposalFile = serde_json::from_str(&remote).unwrap();
        assert_eq!(wire.status, "open");
        assert_eq!(wire.text, "PROPOSED");
        fx.sync_main();
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        let list =
            crate::commands::rule_proposals::list_owner_proposals(&fx.main_db, Some(&gb()), &repo)
                .unwrap();
        let p = list
            .iter()
            .find(|v| v.file_name == "sdh-alpha.helper.json")
            .expect("listed");
        assert_eq!(p.status, "open");
        assert_eq!(
            p.rev.as_deref(),
            Some(proposal_dev_sha(&fx.main_dir).as_str())
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_accepted_proposal_applies_the_canon_and_the_receipt_reaches_the_contributor() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        let rev = proposal_dev_sha(&fx.main_dir);
        let a = crate::commands::rule_proposals::decide(
            &fx.main_db,
            fx.main_repo,
            "sdh-alpha",
            "helper",
            &rev,
            "accept",
        )
        .unwrap();
        assert_eq!(a.status, "rendered", "{:?}", a);
        // Canon applied from the immutable snapshot, receipt on dev.
        assert_eq!(
            fx.main_db
                .get_template_file("_global", "skill.sdh-alpha.md.tmpl")
                .unwrap()
                .unwrap()
                .content,
            "PROPOSED"
        );
        let receipt = dev_text(&fx.main_dir, &receipt_path(&rev)).expect("receipt on dev");
        let d: crate::models::RuleDecisionFile = serde_json::from_str(&receipt).unwrap();
        assert_eq!(d.action, "accept");
        assert_eq!(d.decided_rev, rev);
        // Publish + fetch: pub_state confirms from origin — the pass that
        // pushed read origin BEFORE its own push, so the confirmation lands
        // on the next look at `refs/remotes/origin/dev` (the sweep reads the
        // same remote-tracking ref the push just updated).
        fx.sync_main();
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        sweep_rule_publications(&fx.main_db, &gb(), &repo, &fx.main_dir, "dev");
        let a = fx
            .main_db
            .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        assert_eq!(a.pub_state, "published", "{:?}", a);
        fx.sync_helper();
        let p = fx
            .helper_db
            .get_rule_proposal(fx.helper_repo, "sdh-alpha.helper.json")
            .unwrap()
            .unwrap();
        assert_eq!(p.resolved_action.as_deref(), Some("accept"));
        assert_eq!(p.resolved_by.as_deref(), Some("owner"));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn rule_proposals_manual_acceptance_survives_behind_dev_and_publishes_in_one_project_sync() {
        use crate::commands::rule_proposals::{queue_rule_decision, refresh_catalogs};
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        let other = fx._tmp.path().join("reader");
        g(
            fx._tmp.path(),
            &[
                "clone",
                "-q",
                "--config",
                "core.autocrlf=false",
                "-b",
                "dev",
                fx.origin.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        configure(&other);
        g(&other, &["checkout", "-q", "-b", "reader-dev"]);
        let other_db = AppDb::new(fx._tmp.path().join("reader.db")).unwrap();
        other_db.set_setting("github_login", "reader").unwrap();
        seed_rule(&other_db);
        let other_repo = other_db
            .upsert_repository("Owner/api", None, None, None, None, None)
            .map(|r| other_db.bump_repo_id(r.id))
            .unwrap();
        other_db
            .set_repo_local_path(other_repo, Some(other.to_str().unwrap()))
            .unwrap();
        other_db
            .set_autocommit_branch(other_repo, Some("reader-dev"))
            .unwrap();
        write(
            &fx.main_dir,
            ".sdh/requests/reader.json",
            "{\"login\":\"reader\",\"branch\":\"reader-dev\"}",
        );
        approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "reader").unwrap();
        sync_once(&other_db);
        fx.catch_up_main();
        fx.main_db
            .set_repo_rule_proposals_mode(fx.main_repo, "manual")
            .unwrap();
        fx.main_db
            .set_setting("auto_sync_enabled", "false")
            .unwrap();
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        push_onto_remote_dev(&fx, "note.txt", "fetched but not merged\n", "helper-dev");
        g(&fx.main_dir, &["fetch", "-q", "origin"]);
        refresh_catalogs(&fx.main_db);
        let rev = proposal_dev_sha(&fx.main_dir);
        let local = g(&fx.main_dir, &["rev-parse", "dev"]);
        assert!(matches!(
            dev_write_tip(&gb(), &fx.main_dir, "dev").unwrap(),
            DevWriteTip::Blocked
        ));
        let guard = specs_policy_guard(fx.main_repo);
        let held = guard.lock().unwrap();
        let a = std::thread::scope(|scope| {
            let (send, receive) = std::sync::mpsc::channel();
            let fx = &fx;
            let rev = &rev;
            let queue = scope.spawn(move || {
                let _ = send.send(queue_rule_decision(
                    &fx.main_db,
                    fx.main_repo,
                    "sdh-alpha",
                    "helper",
                    rev,
                    "accept",
                ));
            });
            let result = receive.recv_timeout(Duration::from_millis(500));
            drop(held);
            queue.join().unwrap();
            result
                .expect("recording the decision must not wait for the Git lock")
                .unwrap()
        });
        assert_eq!(a.status, "prepared");
        assert_eq!(g(&fx.main_dir, &["rev-parse", "dev"]), local);
        assert!(fx.remote_file("dev", &receipt_path(&rev)).is_none());
        let home = tempfile::tempdir().unwrap();
        let outcome = super::super::project_sync::run_project_sync_in(
            &fx.main_db,
            fx.project_id,
            Some(home.path().into()),
        )
        .unwrap();
        assert!(
            outcome
                .errors
                .iter()
                .all(|e| !format!("{e:?}").contains("shared_blocked")),
            "{outcome:?}"
        );
        assert!(
            fx.remote_file("dev", &receipt_path(&rev)).is_some(),
            "{outcome:?}"
        );
        assert_eq!(
            fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md")
                .as_deref(),
            Some("PROPOSED")
        );
        fx.sync_helper();
        let received = fx
            .helper_db
            .get_rule_proposal(fx.helper_repo, "sdh-alpha.helper.json")
            .unwrap()
            .unwrap();
        assert_eq!(received.resolved_action.as_deref(), Some("accept"));
        sync_once(&other_db);
        let text = other_db
            .get_template_file("_global", "skill.sdh-alpha.md.tmpl")
            .unwrap()
            .unwrap()
            .content;
        assert_eq!(
            text, "PROPOSED",
            "another contributor must adopt the new canon on their own sync"
        );
    }

    /// T-000264 S6: the auto-mode round trip — the machine, not a click.
    /// Same fixture as the manual accept test, but the decision falls out
    /// of `auto_decide_rule_proposals`: the scan must find the proposal,
    /// the chain-inherited base must match the owner's canon, the receipt
    /// must travel back, and the row must carry the machine's mark.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_auto_mode_proposal_is_decided_by_the_machine_and_the_receipt_reaches_the_contributor() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        propose(&fx, "FIRST DRAFT");
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        // Call the production post-pass with rendering scoped to the fixture.
        let outcome = super::super::project_sync::finish_rule_proposals(&fx.main_db, None);
        assert_eq!(outcome.accepted, 1, "{:?}", outcome.errors);
        assert_eq!(outcome.held, 0);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        let rev = proposal_dev_sha(&fx.main_dir);
        let a = fx
            .main_db
            .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        assert_eq!(a.status, "rendered", "{:?}", a);
        assert!(a.auto_decided, "the row must carry the machine's mark");
        // Canon applied from the immutable snapshot, receipt on dev —
        // the same machine the manual click would have driven.
        assert_eq!(
            fx.main_db
                .get_template_file("_global", "skill.sdh-alpha.md.tmpl")
                .unwrap()
                .unwrap()
                .content,
            "PROPOSED"
        );
        let receipt = dev_text(&fx.main_dir, &receipt_path(&rev)).expect("receipt on dev");
        let d: crate::models::RuleDecisionFile = serde_json::from_str(&receipt).unwrap();
        assert_eq!(d.action, "accept");
        assert_eq!(d.decided_rev, rev);
        // Publish + contributor resolution — the round trip completes.
        fx.sync_main();
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        sweep_rule_publications(&fx.main_db, &gb(), &repo, &fx.main_dir, "dev");
        fx.sync_helper();
        let p = fx
            .helper_db
            .get_rule_proposal(fx.helper_repo, "sdh-alpha.helper.json")
            .unwrap()
            .unwrap();
        assert_eq!(p.resolved_action.as_deref(), Some("accept"));
        assert_eq!(p.resolved_by.as_deref(), Some("owner"));
        // A second sweep is a no-op: the acceptance row exists, so the
        // proposal never re-enters the candidate set (idempotence is what
        // makes the per-pass hook safe).
        let again = super::super::project_sync::finish_rule_proposals(&fx.main_db, None);
        assert_eq!(again.accepted, 0);
        assert_eq!(again.held, 0);
        assert!(again.errors.is_empty(), "{:?}", again.errors);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_prepared_row_resumes_decided_when_the_receipt_is_already_there() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        let rev = proposal_dev_sha(&fx.main_dir);
        // Crash-sim: the receipt reached dev but the row still says
        // `prepared` — the resume must find the identical receipt and
        // continue at `decided`, never re-commit it.
        let receipt = serde_json::to_string(&crate::models::RuleDecisionFile {
            format: 1,
            action: "accept".into(),
            login: "helper".into(),
            rule: "sdh-alpha".into(),
            decided_by: "owner".into(),
            decided_at: "2026-11-08T00:00:00Z".into(),
            decided_rev: rev.clone(),
            seq: 1,
        })
        .unwrap();
        write(&fx.main_dir, &receipt_path(&rev), &receipt);
        g(&fx.main_dir, &["add", ".sdh/rule-decisions"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "receipt"]);
        fx.main_db
            .insert_rule_acceptance(&crate::models::RuleAcceptance {
                repo_id: fx.main_repo,
                rule: "sdh-alpha".into(),
                proposer_login: "helper".into(),
                decided_rev: rev.clone(),
                action: "accept".into(),
                receipt_json: receipt.clone(),
                proposal_text: "PROPOSED".into(),
                status: "prepared".into(),
                pub_state: "pending".into(),
                base_canon_hash: rp::sha256_hex(b"CANON"),
                canon_hash: None,
                auto_decided: false,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .unwrap();
        let (resumed, issues) = crate::commands::rule_proposals::sweep_acceptances(
            &fx.main_db,
            &gb(),
            &fx.main_dir,
            fx.main_repo,
            "dev",
            None,
        );
        assert!(issues.is_empty(), "{:?}", issues);
        assert_eq!(resumed, 1);
        let a = fx
            .main_db
            .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        // Identical receipt → decided → canon applied → rendered, all in
        // one resume.
        assert_eq!(a.status, "rendered", "{:?}", a);
        assert_eq!(
            fx.main_db
                .get_template_file("_global", "skill.sdh-alpha.md.tmpl")
                .unwrap()
                .unwrap()
                .content,
            "PROPOSED"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_prepared_row_expires_only_when_no_receipt_exists() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        // The proposal moved past the rev this row decided on — with no
        // receipt at its path, `prepared` expires and stays out of the
        // publication queue forever.
        let stale = "0".repeat(40);
        let receipt = serde_json::to_string(&crate::models::RuleDecisionFile {
            format: 1,
            action: "accept".into(),
            login: "helper".into(),
            rule: "sdh-alpha".into(),
            decided_by: "owner".into(),
            decided_at: "2026-11-08T00:00:00Z".into(),
            decided_rev: stale.clone(),
            seq: 1,
        })
        .unwrap();
        fx.main_db
            .insert_rule_acceptance(&crate::models::RuleAcceptance {
                repo_id: fx.main_repo,
                rule: "sdh-alpha".into(),
                proposer_login: "helper".into(),
                decided_rev: stale.clone(),
                action: "accept".into(),
                receipt_json: receipt,
                proposal_text: "PROPOSED".into(),
                status: "prepared".into(),
                pub_state: "pending".into(),
                base_canon_hash: "x".into(),
                canon_hash: None,
                auto_decided: false,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .unwrap();
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        let out = crate::commands::rule_proposals::sweep_repo_rule_channel(
            &fx.main_db,
            Some(&gb()),
            fx.main_repo,
            None,
        );
        let a = fx
            .main_db
            .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &stale)
            .unwrap()
            .unwrap();
        assert_eq!(a.status, "expired", "{:?} {:?}", a, out.issues);
        assert!(fx
            .main_db
            .list_publishable_rule_acceptances()
            .unwrap()
            .iter()
            .all(|x| x.decided_rev != stale));
        let _ = repo;
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_receipt_erased_by_a_divergence_reset_is_republished_from_the_row() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        let rev = proposal_dev_sha(&fx.main_dir);
        crate::commands::rule_proposals::decide(
            &fx.main_db,
            fx.main_repo,
            "sdh-alpha",
            "helper",
            &rev,
            "accept",
        )
        .unwrap();
        // The receipt was committed but lost to a reset — the file is gone
        // from dev while the row says decided+pending.
        let rel = receipt_path(&rev);
        g(&fx.main_dir, &["rm", "-q", &rel]);
        g(
            &fx.main_dir,
            &["commit", "-q", "-m", "reset the receipt away"],
        );
        assert!(dev_text(&fx.main_dir, &rel).is_none());
        // The publication sweep recreates the commit from `receipt_json`
        // without rolling the row back.
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        let issues = sweep_rule_publications(&fx.main_db, &gb(), &repo, &fx.main_dir, "dev");
        assert!(issues.is_empty(), "{:?}", issues);
        assert!(dev_text(&fx.main_dir, &rel).is_some());
        let a = fx
            .main_db
            .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        assert_eq!(a.status, "rendered");
        assert_eq!(a.pub_state, "pending");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_permanent_push_refusal_marks_the_receipt_blocked() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        let rev = proposal_dev_sha(&fx.main_dir);
        crate::commands::rule_proposals::decide(
            &fx.main_db,
            fx.main_repo,
            "sdh-alpha",
            "helper",
            &rev,
            "accept",
        )
        .unwrap();
        // A permanent refusal on refs/heads/dev — the protected-branch
        // shape — marks every pending receipt of this repo `blocked`.
        let hook = fx.origin.join("hooks/update");
        fs::write(
            &hook,
            "#!/bin/sh\nif [ \"$1\" = \"refs/heads/dev\" ]; then\n  echo \"error: GH006: Protected branch update failed for $1\" >&2\n  exit 1\nfi\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fx.sync_main();
        let a = fx
            .main_db
            .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        assert_eq!(a.pub_state, "blocked", "{:?}", a);
        // The queue keeps it — `blocked` is retryable, not terminal.
        assert!(fx
            .main_db
            .list_publishable_rule_acceptances()
            .unwrap()
            .iter()
            .any(|x| x.decided_rev == rev));
        // The refusal lifted: the next push carries dev, the next sync's
        // origin check settles `published`.
        fs::remove_file(&hook).unwrap();
        fx.sync_main();
        fx.sync_main();
        let a = fx
            .main_db
            .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        assert_eq!(a.pub_state, "published", "{:?}", a);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn disable_removes_the_catalogs_from_dev_and_cleans_the_tables() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        let rev = proposal_dev_sha(&fx.main_dir);
        crate::commands::rule_proposals::decide(
            &fx.main_db,
            fx.main_repo,
            "sdh-alpha",
            "helper",
            &rev,
            "accept",
        )
        .unwrap();
        fx.sync_main();
        assert!(dev_text(&fx.main_dir, &receipt_path(&rev)).is_some());
        assert!(!fx
            .main_db
            .list_rule_acceptances(fx.main_repo)
            .unwrap()
            .is_empty());
        disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        // Both catalogs left dev with the rest of `.sdh/`…
        assert_eq!(fx.remote_file("dev", &receipt_path(&rev)), None);
        assert_eq!(
            fx.remote_file("dev", ".sdh/rule-proposals/sdh-alpha.helper.json"),
            None
        );
        // …and the local state died with the share.
        assert!(fx
            .main_db
            .list_rule_acceptances(fx.main_repo)
            .unwrap()
            .is_empty());
        assert!(fx
            .main_db
            .list_rule_proposals(fx.main_repo)
            .unwrap()
            .is_empty());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_withdrawn_proposal_uploads_and_the_owner_sees_the_terminal_state() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        // The contributor withdraws — its own file, a terminal version at
        // the SAME seq.
        fx.helper_db
            .set_rule_proposal_status(fx.helper_repo, "sdh-alpha.helper.json", "withdrawn")
            .unwrap();
        fx.sync_helper();
        let remote = fx
            .remote_file("dev", ".sdh/rule-proposals/sdh-alpha.helper.json")
            .expect("the withdrawn version reached origin/dev");
        let wire: crate::models::RuleProposalFile = serde_json::from_str(&remote).unwrap();
        assert_eq!(wire.status, "withdrawn");
        assert_eq!(wire.seq, 1);
        fx.sync_main();
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        let list =
            crate::commands::rule_proposals::list_owner_proposals(&fx.main_db, Some(&gb()), &repo)
                .unwrap();
        let p = list
            .iter()
            .find(|v| v.file_name == "sdh-alpha.helper.json")
            .expect("listed");
        assert_eq!(p.status, "withdrawn");
    }

    // ----- T-000257: detached publication provenance -------------------------

    /// A repo whose `dev` carries unpushed commits while the remote tip moved
    /// with foreign work — the shape that made the naive `shared_commit_on_tip`
    /// delete remote-only files (the lensa inbox incident).
    fn detached_fixture() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        write(d, "README.md", "hi\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "init"]);
        dir
    }

    /// `dev` diverged from `tip` at `base`: `tip` then gained `remote_adds`,
    /// `dev` gained `local_adds` (committed as its own tip).
    fn diverge(
        d: &Path,
        remote_adds: &[(&str, &str)],
        local_adds: &[(&str, &str)],
        local_rms: &[&str],
    ) -> (String, String) {
        g(d, &["checkout", "-q", "-b", "tip"]);
        for (rel, content) in remote_adds {
            write(d, rel, content);
        }
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "foreign work"]);
        let remote = g(d, &["rev-parse", "tip"]);
        g(d, &["checkout", "-q", "dev"]);
        for rel in local_rms {
            g(d, &["rm", "-q", rel]);
        }
        for (rel, content) in local_adds {
            write(d, rel, content);
        }
        write(d, "src/private.rs", "fn secret() {}\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "ours"]);
        let local = g(d, &["rev-parse", "dev"]);
        (local, remote)
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn detached_publication_keeps_foreign_work_and_publishes_our_retraction() {
        let dir = detached_fixture();
        let d = dir.path();
        write(d, "docs/InOutBox/inbox/q/REQ-001_x.md", "body\n");
        write(d, "docs/InOutBox/inbox/q/REQ-001_x.response.md", "ans\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "base"]);
        let (local, remote) = diverge(
            d,
            &[("docs/InOutBox/inbox/q/REQ-002_y.md", "foreign\n")],
            &[],
            &["docs/InOutBox/inbox/q/REQ-001_x.md"],
        );
        let spec = vec!["docs/InOutBox".to_string()];
        let sha = shared_commit_on_tip(
            &gb(),
            d,
            &local,
            &remote,
            "me",
            &spec,
            &[],
            &Some(BTreeSet::new()),
            &mut Vec::new(),
        )
        .unwrap()
        .expect("the retraction must publish");
        // The foreign delivery survives — this line is the regression.
        assert_eq!(
            g(
                d,
                &["show", &format!("{sha}:docs/InOutBox/inbox/q/REQ-002_y.md")]
            ),
            "foreign"
        );
        // The response, untouched on both sides, stays.
        assert_eq!(
            g(
                d,
                &[
                    "show",
                    &format!("{sha}:docs/InOutBox/inbox/q/REQ-001_x.response.md")
                ]
            ),
            "ans"
        );
        // Our retraction publishes.
        assert!(g(
            d,
            &[
                "ls-tree",
                "--name-only",
                &sha,
                "--",
                "docs/InOutBox/inbox/q/REQ-001_x.md"
            ]
        )
        .is_empty());
        // The user's private commit never travels.
        assert!(g(d, &["ls-tree", "--name-only", &sha, "--", "src/private.rs"]).is_empty());
        // And the local ref is not moved — the commit stands on the remote tip.
        assert_eq!(g(d, &["rev-parse", "dev"]), local);
        assert_eq!(g(d, &["rev-parse", &format!("{sha}^")]), remote);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn detached_publication_does_not_overwrite_newer_foreign_work() {
        // The "todo ghost": our tree's stale copy must not replace the
        // remote's newer version.
        let dir = detached_fixture();
        let d = dir.path();
        write(d, "docs/todo.md", &todo(&["T-000001"]));
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "base"]);
        let (local, remote) = diverge(
            d,
            &[("docs/todo.md", &todo(&["T-000001", "T-000002"]))],
            &[],
            &[],
        );
        let spec = vec!["docs/todo.md".to_string()];
        assert_eq!(
            shared_commit_on_tip(
                &gb(),
                d,
                &local,
                &remote,
                "me",
                &spec,
                &[],
                &Some(BTreeSet::new()),
                &mut Vec::new(),
            )
            .unwrap(),
            None,
            "a stale local copy must not publish"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn detached_publication_merges_task_files_by_id() {
        let dir = detached_fixture();
        let d = dir.path();
        write(d, "docs/todo.md", &todo(&["T-000001"]));
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "base"]);
        let (local, remote) = diverge(
            d,
            &[("docs/todo.md", &todo(&["T-000001", "T-000002"]))],
            &[("docs/todo.md", &todo(&["T-000001", "T-000003"]))],
            &[],
        );
        let spec = vec!["docs/todo.md".to_string()];
        let sha = shared_commit_on_tip(
            &gb(),
            d,
            &local,
            &remote,
            "me",
            &spec,
            &[],
            &Some(BTreeSet::new()),
            &mut Vec::new(),
        )
        .unwrap()
        .expect("both sides added a row — the merge must publish");
        let merged = g(d, &["show", &format!("{sha}:docs/todo.md")]);
        for id in ["T-000001", "T-000002", "T-000003"] {
            assert!(merged.contains(id), "missing {}:\n{}", id, merged);
        }
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn detached_publication_reuses_the_existing_blob_under_clean_filters() {
        // A blob already in the object store rides through by id. Re-hashing
        // its bytes with `hash-object --path` would run the clean filters a
        // second time: CRLF bytes under a `text` attribute lose the CR, and
        // UTF-8 bytes under `working-tree-encoding=UTF-16` are decoded as
        // UTF-16 — both produce a DIFFERENT object.
        let dir = detached_fixture();
        let d = dir.path();
        write(d, "docs/base.md", "base\n");
        // The attributes are committed first so the blobs below are stored
        // THROUGH the clean filters — their object ids are the filtered
        // form — and so the worktree still carries them when the detached
        // publication runs.
        write(
            d,
            ".gitattributes",
            "*.raw text\n*.enc working-tree-encoding=UTF-16\n",
        );
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "base"]);
        g(d, &["checkout", "-q", "-b", "tip"]);
        write(d, "docs/InOutBox/inbox/q/REQ-002_y.md", "foreign\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "foreign work"]);
        let remote = g(d, &["rev-parse", "tip"]);
        g(d, &["checkout", "-q", "dev"]);
        // Our side carries raw-CRLF and UTF-8-stored blobs the remote fork
        // never had: they publish, and a naive publisher would re-filter them.
        write(d, "docs/x.raw", "a\r\nb\r\n");
        // `working-tree-encoding=UTF-16` requires a BOM in the worktree file —
        // real UTF-16LE bytes, not a string written as UTF-8.
        let enc: Vec<u8> = [0xFFu8, 0xFE]
            .into_iter()
            .chain(
                "encoded payload\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            )
            .collect();
        std::fs::write(d.join("docs/y.enc"), enc).unwrap();
        write(d, "src/private.rs", "fn secret() {}\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "private"]);
        let local = g(d, &["rev-parse", "dev"]);
        let raw_blob = g(d, &["rev-parse", "dev:docs/x.raw"]);
        let enc_blob = g(d, &["rev-parse", "dev:docs/y.enc"]);

        let spec = vec!["docs".to_string()];
        let sha = shared_commit_on_tip(
            &gb(),
            d,
            &local,
            &remote,
            "me",
            &spec,
            &[],
            &Some(BTreeSet::new()),
            &mut Vec::new(),
        )
        .unwrap()
        .expect("the new blobs must publish");
        assert_eq!(
            g(d, &["rev-parse", &format!("{sha}:docs/x.raw")]),
            raw_blob,
            "a CRLF blob must keep its id, not be re-cleaned"
        );
        assert_eq!(
            g(d, &["rev-parse", &format!("{sha}:docs/y.enc")]),
            enc_blob,
            "an already-clean blob must keep its id under working-tree-encoding"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn detached_publication_lets_a_remote_re_add_after_a_common_delete_live() {
        // The file was deleted BEFORE the histories forked, then the remote
        // side re-added the same bytes. A historical lookup that ignores the
        // merge base reads that as "we deleted it" and publishes a delete —
        // the exact A/D oscillation T-000257 exists to kill.
        let dir = detached_fixture();
        let d = dir.path();
        write(d, "docs/shared.md", "shared bytes\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "shared file"]);
        g(d, &["rm", "-q", "docs/shared.md"]);
        g(d, &["commit", "-q", "-m", "common deletion"]);
        let (local, remote) = diverge(
            d,
            &[("docs/shared.md", "shared bytes\n")], // remote re-adds the same bytes
            &[],
            &[],
        );
        let spec = vec!["docs".to_string()];
        let published = shared_commit_on_tip(
            &gb(),
            d,
            &local,
            &remote,
            "me",
            &spec,
            &[],
            &Some(BTreeSet::new()),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            published, None,
            "a remote re-add after a common deletion is foreign work, not our retraction"
        );
        // The re-added bytes really are the historically deleted ones — the
        // case the old historical-fallback read as our retraction.
        assert_eq!(
            g(d, &["rev-parse", "tip:docs/shared.md"]),
            g(d, &["rev-parse", "dev~2:docs/shared.md"]),
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn detached_publication_repairs_sole_writer_drift_with_unchanged_canon() {
        // The branch rewrote a file only this repo authors (a skill's canon
        // text — the shape a released proposal leaves behind). Ours equals
        // the merge base, so the stale-side shortcut must not let the drift
        // stand: sole-writer paths publish canon regardless (T-000257).
        let dir = detached_fixture();
        let d = dir.path();
        write(d, "docs/sdh_skills/some-rule.md", "canon\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "canon"]);
        let (local, remote) = diverge(
            d,
            &[("docs/sdh_skills/some-rule.md", "rewritten on the branch\n")],
            &[],
            &[],
        );
        let spec = vec!["docs".to_string()];
        let sha = shared_commit_on_tip(
            &gb(),
            d,
            &local,
            &remote,
            "me",
            &spec,
            &[],
            &Some(BTreeSet::new()),
            &mut Vec::new(),
        )
        .unwrap()
        .expect("canon must republish over sole-writer drift");
        assert_eq!(
            g(
                d,
                &["rev-parse", &format!("{sha}:docs/sdh_skills/some-rule.md")]
            ),
            g(d, &["rev-parse", "dev:docs/sdh_skills/some-rule.md"]),
            "the branch gets the canon blob back"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn detached_publication_preserves_the_source_entry_mode() {
        // A blob rides through by id; its tree entry mode rides too — an
        // executable must not come out the other side as `100644`, nor a
        // symlink as a plain file holding the target text (T-000257).
        let dir = detached_fixture();
        let d = dir.path();
        write(d, "docs/base.md", "base\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "base"]);
        let (_, remote) = diverge(d, &[("docs/foreign.md", "foreign\n")], &[], &[]);
        write(d, "docs/tool.sh", "#!/bin/sh\nexit 0\n");
        g(d, &["add", "docs/tool.sh"]);
        g(d, &["update-index", "--chmod=+x", "docs/tool.sh"]);
        let blob = g(d, &["hash-object", "-w", "docs/tool.sh"]);
        g(
            d,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("120000,{},docs/link.sh", blob),
            ],
        );
        g(d, &["commit", "-q", "-m", "exec + symlink"]);
        let local = g(d, &["rev-parse", "dev"]);
        let spec = vec!["docs".to_string()];
        let sha = shared_commit_on_tip(
            &gb(),
            d,
            &local,
            &remote,
            "me",
            &spec,
            &[],
            &Some(BTreeSet::new()),
            &mut Vec::new(),
        )
        .unwrap()
        .expect("the exec and symlink entries must publish");
        let tree = g(
            d,
            &[
                "ls-tree",
                sha.as_str(),
                "--",
                "docs/tool.sh",
                "docs/link.sh",
            ],
        );
        assert!(tree.contains("100755"), "executable mode rides: {tree}");
        assert!(tree.contains("120000"), "symlink mode rides: {tree}");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn detached_publication_leaves_paths_outside_the_spec_alone() {
        // `.sdh/rule-proposals/` has its own transport; `.github/` is the
        // user's — neither is the shared spec's business.
        let dir = detached_fixture();
        let d = dir.path();
        write(d, ".github/workflows/ci.yml", "on: push\n");
        write(d, "docs/todo.md", &todo(&["T-000001"]));
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "base"]);
        let (local, remote) = diverge(
            d,
            &[
                (".sdh/rule-proposals/sdh-alpha.helper.json", "{}\n"),
                ("docs/todo.md", &todo(&["T-000001", "T-000002"])),
            ],
            &[],
            &[],
        );
        let spec = vec!["docs/todo.md".to_string()];
        let res = shared_commit_on_tip(
            &gb(),
            d,
            &local,
            &remote,
            "me",
            &spec,
            &[],
            &Some(BTreeSet::new()),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(res, None, "nothing in scope differs");
        // And the out-of-scope file on the remote is untouched either way.
        assert_eq!(
            g(
                d,
                &["show", "tip:.sdh/rule-proposals/sdh-alpha.helper.json"]
            ),
            "{}"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_held_skill_path_is_never_written_to_the_proposers_branch() {
        // The proposer's own branch keeps the proposed text while the
        // proposal is unresolved — `sole_writer` must not clobber it. The
        // sibling file is the control: it still gets the canon.
        let dir = detached_fixture();
        let d = dir.path();
        write(d, "docs/sdh_skills/sdh-alpha.md", "CANON\n");
        write(d, "docs/sdh_skills/sdh-beta.md", "CANON\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "canon"]);
        g(d, &["checkout", "-q", "-b", "helper-dev"]);
        write(d, "docs/sdh_skills/sdh-alpha.md", "PROPOSED\n");
        write(d, "docs/sdh_skills/sdh-beta.md", "PROPOSED\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "the proposal texts"]);
        g(d, &["checkout", "-q", "dev"]);
        write(d, "docs/sdh_skills/sdh-alpha.md", "CANON2\n");
        write(d, "docs/sdh_skills/sdh-beta.md", "CANON2\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "newer canon"]);
        let spec = vec!["docs/sdh_skills".to_string()];
        let held = BTreeSet::from(["docs/sdh_skills/sdh-alpha.md".to_string()]);
        plumb_into_branch(
            &gb(),
            d,
            "helper-dev",
            &spec,
            "me",
            &[],
            &Some(held),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            g(d, &["show", "helper-dev:docs/sdh_skills/sdh-alpha.md"]),
            "PROPOSED",
            "the held skill keeps the proposed text"
        );
        assert_eq!(
            g(d, &["show", "helper-dev:docs/sdh_skills/sdh-beta.md"]),
            "CANON2",
            "an un-held skill takes the canon as before"
        );
    }

    // ----- T-000257: pending skill holds ------------------------------------

    /// A single-branch repo plus a db knowing `sdh-alpha` — the fixture for
    /// `pending_skill_holds`, which reads the proposal catalogs OFF dev.
    fn proposal_repo() -> (tempfile::TempDir, AppDb) {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        g(d, &["init", "-q"]);
        g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(d);
        write(d, "README.md", "x\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-q", "-m", "init"]);
        let db = AppDb::new(dir.path().join("test.db")).unwrap();
        db.upsert_template_file("_global", "skill.sdh-alpha.md.tmpl", "CANON", false)
            .unwrap();
        (dir, db)
    }

    fn proposal_json(login: &str, rule: &str, status: &str) -> String {
        serde_json::json!({
            "format": 1u32, "login": login, "rule": rule, "text": "PROPOSED",
            "at": "2026-11-18T00:00:00Z", "seq": 1, "status": status,
        })
        .to_string()
    }

    fn commit_proposal(d: &Path, file_name: &str, json: &str) -> String {
        write(d, &format!(".sdh/rule-proposals/{file_name}"), json);
        g(d, &["add", ".sdh"]);
        g(d, &["commit", "-q", "-m", "proposal"]);
        g(
            d,
            &["rev-parse", &format!("dev:.sdh/rule-proposals/{file_name}")],
        )
    }

    /// Snapshot + held-set in one call: the shape the old `pending_skill_holds`
    /// had before the catalogs were hoisted to one read per pass.
    fn holds(db: &AppDb, d: &Path, dev: &str, login: &str) -> BTreeSet<String> {
        load_proposal_snapshot(db, &gb(), d, dev)
            .map(|s| held_skills_for(&s, login))
            .expect("catalogs read")
    }

    const HELD: &str = "docs/sdh_skills/sdh-alpha.md";

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn catalog_batch_keeps_the_next_chunk_and_reports_bad_neighbors() {
        let (dir, _db) = proposal_repo();
        let d = dir.path();
        for i in 0..40 {
            let login = format!("helper{i}");
            write(
                d,
                &format!(".sdh/rule-proposals/sdh-alpha.{login}.json"),
                &proposal_json(&login, "sdh-alpha", "open"),
            );
        }
        write(d, ".sdh/rule-proposals/sdh-alpha.bad.json", "invalid");
        write(
            d,
            ".sdh/rule-proposals/sdh-alpha.big.json",
            &"x".repeat(rp::MAX_ARTIFACT_BYTES as usize + 1),
        );
        g(d, &["add", ".sdh"]);
        g(d, &["commit", "-qm", "catalog"]);
        g(d, &["update-ref", "refs/remotes/origin/dev", "HEAD"]);
        let mut issues = Vec::new();
        let cats = proposal_catalogs(
            &gb(),
            d,
            "dev",
            &|rule| rule == "sdh-alpha",
            &mut issues,
            true,
        );
        assert_eq!(cats.local.0.len(), 40);
        assert_eq!(cats.origin.0, cats.local.0);
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(issues
            .iter()
            .any(|e| e.contains("bad.json") && e.contains("invalid JSON")));
        assert!(issues
            .iter()
            .any(|e| e.contains("big.json") && e.contains("too large")));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn an_open_proposal_holds_its_skill_on_the_proposers_branch() {
        let (dir, db) = proposal_repo();
        commit_proposal(
            dir.path(),
            "sdh-alpha.helper.json",
            &proposal_json("helper", "sdh-alpha", "open"),
        );
        let held = holds(&db, dir.path(), "dev", "helper");
        assert_eq!(held, BTreeSet::from([HELD.to_string()]));
        // Another login's branch is not the proposer's.
        let other = holds(&db, dir.path(), "dev", "someone");
        assert!(other.is_empty());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_decided_proposal_releases_the_hold() {
        let (dir, db) = proposal_repo();
        let d = dir.path();
        let sha = commit_proposal(
            d,
            "sdh-alpha.helper.json",
            &proposal_json("helper", "sdh-alpha", "open"),
        );
        let receipt = serde_json::json!({
            "format": 1u32, "action": "accept", "login": "helper",
            "rule": "sdh-alpha", "decided_by": "Owner",
            "decided_at": "2026-11-18T01:00:00Z", "decided_rev": sha, "seq": 1,
        })
        .to_string();
        write(
            d,
            &format!(".sdh/rule-decisions/sdh-alpha.helper.{sha}.json"),
            &receipt,
        );
        g(d, &["add", ".sdh"]);
        g(d, &["commit", "-q", "-m", "decision"]);
        let held = holds(&db, d, "dev", "helper");
        assert!(
            held.is_empty(),
            "the receipt releases the skill: {:?}",
            held
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_withdrawn_proposal_holds_nothing() {
        let (dir, db) = proposal_repo();
        commit_proposal(
            dir.path(),
            "sdh-alpha.helper.json",
            &proposal_json("helper", "sdh-alpha", "withdrawn"),
        );
        let held = holds(&db, dir.path(), "dev", "helper");
        assert!(held.is_empty());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_malformed_proposal_still_holds_its_skill_by_name() {
        let (dir, db) = proposal_repo();
        // Garbage the catalog reader cannot parse: the name is enough to hold.
        commit_proposal(dir.path(), "sdh-alpha.helper.json", "not json {{{");
        let held = holds(&db, dir.path(), "dev", "helper");
        assert_eq!(held, BTreeSet::from([HELD.to_string()]));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_proposal_on_origin_dev_alone_still_holds() {
        // The local dev lags `origin/dev`: the proposal exists only on the
        // fetched snapshot and must still hold the skill.
        let (dir, db) = proposal_repo();
        let d = dir.path();
        commit_proposal(
            d,
            "sdh-alpha.helper.json",
            &proposal_json("helper", "sdh-alpha", "open"),
        );
        let tip = g(d, &["rev-parse", "dev"]);
        g(d, &["update-ref", "refs/remotes/origin/dev", &tip]);
        g(d, &["reset", "-q", "--hard", "dev~1"]);
        assert!(g(d, &["ls-tree", "--name-only", "dev", "--", ".sdh"]).is_empty());
        let held = holds(&db, d, "dev", "helper");
        assert_eq!(held, BTreeSet::from([HELD.to_string()]));
    }

    // ----- T-000261: the union catalog view ---------------------------------

    fn prop(seq: i64, status: &str, text: &str) -> RuleProposalFile {
        RuleProposalFile {
            format: crate::models::PROPOSAL_FORMAT,
            login: "helper".into(),
            rule: "sdh-alpha".into(),
            text: text.into(),
            at: "2026-11-18T00:00:00Z".into(),
            seq,
            status: status.into(),
            base_canon_hash: None,
        }
    }

    fn dec(rev: &str) -> crate::models::RuleDecisionFile {
        crate::models::RuleDecisionFile {
            format: 1,
            action: "accept".into(),
            login: "helper".into(),
            rule: "sdh-alpha".into(),
            decided_by: "owner".into(),
            decided_at: "2026-11-18T01:00:00Z".into(),
            decided_rev: rev.into(),
            seq: 1,
        }
    }

    const PNAME: &str = "sdh-alpha.helper.json";
    const PPATH: &str = ".sdh/rule-proposals/sdh-alpha.helper.json";

    #[test]
    fn union_proposals_fold_by_the_effective_version_not_the_read_order() {
        // Greater seq wins, whichever rev the fold saw first.
        let older: ProposalMap = BTreeMap::from([(
            PNAME.to_string(),
            ("s1".to_string(), prop(1, "open", "OLD")),
        )]);
        let newer: ProposalMap = BTreeMap::from([(
            PNAME.to_string(),
            ("s2".to_string(), prop(2, "open", "NEW")),
        )]);
        for maps in [vec![&older, &newer], vec![&newer, &older]] {
            let u = union_proposals(maps);
            let u = &u[PNAME];
            assert_eq!(u.proposal.seq, 2);
            assert_eq!(u.proposal.text, "NEW");
            assert_eq!(u.effective_shas, BTreeSet::from(["s2".to_string()]));
            assert_eq!(
                u.seen_shas,
                BTreeSet::from(["s1".to_string(), "s2".to_string()])
            );
        }
        // Equal seq: the terminal status dominates.
        let open: ProposalMap =
            BTreeMap::from([(PNAME.to_string(), ("s1".to_string(), prop(1, "open", "X")))]);
        let gone: ProposalMap = BTreeMap::from([(
            PNAME.to_string(),
            ("s9".to_string(), prop(1, "withdrawn", "X")),
        )]);
        let u = union_proposals([&open, &gone]);
        assert_eq!(u[PNAME].proposal.status, "withdrawn");
        // Canonically equal content under different blob shas: one version,
        // both aliases resolve (D7 — the CAS accepts either name).
        let a: ProposalMap = BTreeMap::from([(
            PNAME.to_string(),
            ("shaA".to_string(), prop(1, "open", "X")),
        )]);
        let b: ProposalMap = BTreeMap::from([(
            PNAME.to_string(),
            ("shaB".to_string(), prop(1, "open", "X")),
        )]);
        let u = union_proposals([&a, &b]);
        assert_eq!(
            u[PNAME].effective_shas,
            BTreeSet::from(["shaA".to_string(), "shaB".to_string()])
        );
    }

    #[test]
    fn union_decisions_dedup_identical_receipts_and_fail_closed_on_conflicts() {
        // Same name + same sha on both refs: one entry, no conflict.
        let a: DecisionMap =
            BTreeMap::from([("d.json".to_string(), ("s1".to_string(), dec("rev")))]);
        let b = a.clone();
        let u = union_decisions([&a, &b]);
        assert_eq!(u.entries.len(), 1);
        assert!(u.conflicts.is_empty());
        // Same name, different bytes → out of `entries`, into `conflicts`.
        let c: DecisionMap =
            BTreeMap::from([("d.json".to_string(), ("s2".to_string(), dec("rev")))]);
        let u = union_decisions([&a, &c]);
        assert!(u.entries.is_empty());
        assert_eq!(
            u.conflicts["d.json"],
            BTreeSet::from(["s1".to_string(), "s2".to_string()])
        );
    }

    /// A snapshot built by hand — the (names, proposals) pairs per rev the
    /// loader would have produced, folded the way it folds them.
    fn snap(
        revs: Vec<(BTreeMap<String, String>, ProposalMap)>,
        decision_maps: Vec<DecisionMap>,
    ) -> ProposalSnapshot {
        let proposals = union_proposals(revs.iter().map(|(_, p)| p));
        let decisions = union_decisions(decision_maps.iter());
        ProposalSnapshot {
            revs,
            proposals,
            decisions,
        }
    }

    fn names() -> BTreeMap<String, String> {
        BTreeMap::from([(PPATH.to_string(), "x".to_string())])
    }

    #[test]
    fn a_hold_follows_the_effective_version_across_refs() {
        // The stale local rev carries the open seq 1; the origin rev moved
        // to seq 2 AND its receipt arrived. The effective version resolved —
        // the hold releases, even though the visible stale revision never
        // got a receipt of its own (D7b).
        let local: ProposalMap = BTreeMap::from([(
            PNAME.to_string(),
            ("s1".to_string(), prop(1, "open", "OLD")),
        )]);
        let origin: ProposalMap = BTreeMap::from([(
            PNAME.to_string(),
            ("s2".to_string(), prop(2, "open", "NEW")),
        )]);
        let receipts: DecisionMap =
            BTreeMap::from([("r.json".to_string(), ("rs".to_string(), dec("s2")))]);
        let s = snap(
            vec![(names(), local.clone()), (names(), origin)],
            vec![BTreeMap::new(), receipts],
        );
        assert!(held_skills_for(&s, "helper").is_empty());
        // The control: a receipt that names only the STALE revision never
        // resolves the effective one — the skill stays held.
        let origin2: ProposalMap = BTreeMap::from([(
            PNAME.to_string(),
            ("s2".to_string(), prop(2, "open", "NEW")),
        )]);
        let stale_receipt: DecisionMap =
            BTreeMap::from([("r.json".to_string(), ("rs".to_string(), dec("s1")))]);
        let s = snap(
            vec![(names(), local), (names(), origin2)],
            vec![BTreeMap::new(), stale_receipt],
        );
        assert_eq!(
            held_skills_for(&s, "helper"),
            BTreeSet::from([HELD.to_string()])
        );
    }

    /// T-000261/D9: a local dev that lacks the fetched origin tip is stale
    /// or diverged — the proposal channel never forks it: `commit_to_dev`
    /// writes nothing, the branch tip does not move. Checked out here or
    /// not, the gate is the same.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_diverged_local_dev_never_takes_a_proposal_channel_write() {
        let (dir, db) = proposal_repo();
        let d = dir.path();
        // `origin/dev` one commit ahead, then a foreign commit on the local
        // tip — a real divergence, dev checked out in this very worktree.
        let before = g(d, &["rev-parse", "dev"]);
        g(d, &["commit", "-q", "--allow-empty", "-m", "origin-only"]);
        let otip = g(d, &["rev-parse", "dev"]);
        g(d, &["update-ref", "refs/remotes/origin/dev", &otip]);
        g(d, &["reset", "-q", "--hard", &before]);
        g(d, &["commit", "-q", "--allow-empty", "-m", "foreign"]);
        let diverged_tip = g(d, &["rev-parse", "dev"]);
        assert!(matches!(
            dev_write_tip(&gb(), d, "dev").unwrap(),
            DevWriteTip::Blocked
        ));
        let repo = db
            .upsert_repository("o/r", None, None, None, None, None)
            .unwrap();
        let mut pass = new_pass(&repo, d, "helper");
        let change = FileChange {
            rel_path: PathBuf::from(format!("{}/x.json", rp::RULE_PROPOSALS_REL_DIR)),
            content: Some(FileContent::Bytes(b"{}".to_vec())),
        };
        commit_to_dev(&gb(), &mut pass, "dev", &[change], "subject");
        assert_eq!(
            g(d, &["rev-parse", "dev"]),
            diverged_tip,
            "the diverged dev was not forked"
        );
        assert!(!pass.committed);
        assert!(pass
            .notes
            .iter()
            .any(|n| n.status == SharedStatus::Blocked && n.detail.contains("origin tip")));
    }

    /// T-000261/D9: no local dev ref but the origin tip resolves — the
    /// write's base is the origin tip and the branch is created at
    /// `origin + the commit`: it contains the fetched truth by construction.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_missing_local_dev_is_created_at_the_origin_tip_for_a_write() {
        let (dir, db) = proposal_repo();
        let d = dir.path();
        g(d, &["commit", "-q", "--allow-empty", "-m", "origin-only"]);
        let otip = g(d, &["rev-parse", "dev"]);
        g(d, &["update-ref", "refs/remotes/origin/dev", &otip]);
        g(d, &["checkout", "-q", "-b", "other"]);
        g(d, &["update-ref", "-d", "refs/heads/dev"]);
        assert!(matches!(
            dev_write_tip(&gb(), d, "dev").unwrap(),
            DevWriteTip::CreateAtOrigin(_)
        ));
        let repo = db
            .upsert_repository("o/r", None, None, None, None, None)
            .unwrap();
        let mut pass = new_pass(&repo, d, "helper");
        let change = FileChange {
            rel_path: PathBuf::from(format!("{}/x.json", rp::RULE_PROPOSALS_REL_DIR)),
            content: Some(FileContent::Bytes(b"{}".to_vec())),
        };
        commit_to_dev(&gb(), &mut pass, "dev", &[change], "subject");
        assert!(pass.committed);
        let tip = g(d, &["rev-parse", "dev"]);
        assert_eq!(
            g(d, &["rev-parse", &format!("{}^", tip)]),
            otip,
            "the new branch sits on the fetched tip"
        );
        assert_eq!(
            g(
                d,
                &[
                    "show",
                    &format!("dev:{}/x.json", rp::RULE_PROPOSALS_REL_DIR)
                ]
            ),
            "{}"
        );
    }

    /// T-000261, the reported bug end to end: the owner's receipt rides
    /// `origin/dev`; the contributor's LOCAL dev is diverged and cannot
    /// fast-forward. The union read still resolves the proposal — the old
    /// single-ref read never saw the receipt until a manual git repair.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_receipt_on_origin_alone_still_resolves_on_a_diverged_local_dev() {
        let fx = two_installs();
        fx.make_participant();
        seed_rule(&fx.main_db);
        seed_rule(&fx.helper_db);
        propose(&fx, "PROPOSED");
        fx.sync_helper();
        fx.sync_main();
        let rev = proposal_dev_sha(&fx.main_dir);
        crate::commands::rule_proposals::decide(
            &fx.main_db,
            fx.main_repo,
            "sdh-alpha",
            "helper",
            &rev,
            "accept",
        )
        .unwrap();
        fx.sync_main(); // the receipt pushes to origin/dev
                        // The helper's local dev carries a foreign commit — it cannot ff,
                        // so the ref goes stale and the merge side reports the divergence.
        g(&fx.helper_dir, &["checkout", "-q", "dev"]);
        write(&fx.helper_dir, "foreign.txt", "x");
        g(&fx.helper_dir, &["add", "foreign.txt"]);
        g(&fx.helper_dir, &["commit", "-q", "-m", "foreign"]);
        let stale_tip = g(&fx.helper_dir, &["rev-parse", "dev"]);
        g(&fx.helper_dir, &["checkout", "-q", "helper-dev"]);
        fx.sync_helper();
        let p = fx
            .helper_db
            .get_rule_proposal(fx.helper_repo, PNAME)
            .unwrap()
            .unwrap();
        assert_eq!(
            p.resolved_action.as_deref(),
            Some("accept"),
            "the union read resolved the receipt: {:?}",
            p
        );
        assert_eq!(
            g(&fx.helper_dir, &["rev-parse", "dev"]),
            stale_tip,
            "the diverged local dev was not forked or reset by the channel"
        );
    }
}
