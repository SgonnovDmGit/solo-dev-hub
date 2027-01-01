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
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod activation_retry;
pub(super) mod exchange;
pub(crate) mod holds;
pub(in crate::sync) mod inherited_peers;
mod leftovers;
mod maintenance;
mod members;
pub(crate) mod public_hold;
pub(crate) mod quiet;
pub(super) use maintenance::verify_bound_origin;
pub(super) mod req_lanes;
pub use maintenance::ask_to_return;
#[cfg(test)]
pub(super) use maintenance::queue_approval as fixture_queue_chronology_approval;
#[cfg(test)]
pub(super) use maintenance::{
    fixture_maintain_at_version, fixture_maintenance_paused, fixture_maintenance_trace,
    fixture_maintenance_with_fetch, fixture_writer_version_guard,
};
#[cfg(test)]
pub(crate) use maintenance::{maintain_chronology, run_chronology_attempt};
pub(crate) use maintenance::{
    maintenance_candidates, maintenance_status, resume_verified_projects, run_chronology_observed,
    ChronologyAttempt, ChronologyStatus,
};
pub use members::{change_member, member_options};
pub(in crate::sync) mod edit_history;
pub(crate) mod inoutbox;
mod inoutbox_ignore;
pub use inoutbox_ignore::fix_inoutbox_ignore;
mod shortcuts;

use crate::db::AppDb;
use crate::git_memo::{self, is_full_oid};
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
    /// T-000358: the owner has removed this participant.
    Removed,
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
            SharedStatus::Removed => "removed",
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
            SharedStatus::Removed => Code::SharedRemoved,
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
    /// Repos either phase skipped because another operation held them.
    pub busy: BTreeSet<i64>,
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
    crate::startup::wake_repo_chronology(repo_id);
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
        let _ = maintenance::cancel_enrollment(db, repo_id);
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
        if import.last_probe_unix.is_some()
            || import.pending_join.is_some()
            || import.pending_join_probe.is_some()
            || import.first_project_sync.is_some()
        {
            import.last_probe_unix = None;
            import.pending_join = None;
            import.pending_join_probe = None;
            import.first_project_sync = None;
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
        maintenance::cancel_enrollment(db, repo_id)?;
        if db.get_shared_state(repo_id).is_ok_and(|s| {
            s.shared_status.as_deref() == Some(SharedStatus::PendingApproval.as_str())
        }) {
            db.set_shared_status(repo_id, None)
                .map_err(|e| e.to_string())?;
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
        .filter(|l| {
            !SHARED_UNIGNORED_LINES.contains(&l.trim()) && !inoutbox_ignore::exact_rule(l.trim())
        })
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
    let mut args = args.to_vec();
    args.push("--");
    args.extend(paths.iter().map(String::as_str));
    let fixed = git_memo::key(&git.0, root, &args);
    if let Some(known) = fixed.as_deref().and_then(git_memo::recall) {
        return Ok(known);
    }
    let out = spawn_cmd(&git.0)
        .args(&args)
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
    if let Some(key) = fixed {
        git_memo::keep(key, &out.stdout);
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
    let args = ["ls-tree", "-r", "-z", rev];
    if paths.iter().any(|path| path.starts_with(':')) {
        // Do not separate non-literal pathspecs from the ones they qualify.
        return git_bytes(git, root, &args, paths);
    }
    git_bytes_batched(git, root, &args, paths)
}

/// Only for NUL-delimited listings whose path selections form a union.
fn git_bytes_batched(
    git: &GitBinary,
    root: &Path,
    args: &[&str],
    paths: &[String],
) -> Result<Vec<u8>, String> {
    const MAX_ARGS: usize = 24_000;
    let mut out = Vec::new();
    let mut start = 0;
    let mut size = 0;
    for (i, path) in paths.iter().enumerate() {
        let cost = 2 * path.encode_utf16().count() + 3;
        if size + cost > MAX_ARGS && start < i {
            out.extend(git_bytes(git, root, args, &paths[start..i])?);
            start = i;
            size = 0;
        }
        size += cost;
    }
    out.extend(git_bytes(git, root, args, &paths[start..])?);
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

/// Only an unstaged removal may travel with a service commit. Preserve
/// additions and edits even when the index and worktree disagree.
pub(super) fn dirty_req_markers(
    git: &GitBinary,
    root: &Path,
    paths: &[String],
) -> Result<BTreeSet<String>, String> {
    req_marker_holds(git, root, &shared_dirty_paths(git, root, paths)?)
}

fn req_marker_holds(
    git: &GitBinary,
    root: &Path,
    dirty: &[(String, bool)],
) -> Result<BTreeSet<String>, String> {
    let mut markers = BTreeSet::new();
    let mut absent = Vec::new();
    for (path, _) in dirty {
        if !super::local_req_closure::is_req_marker(path) {
            continue;
        }
        match std::fs::symlink_metadata(root.join(path)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => absent.push(path.clone()),
            _ => {
                markers.insert(path.clone());
            }
        }
    }
    markers.extend(super::local_req_closure::staged(git, root, &absent)?);
    Ok(markers)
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
    let args = ["cat-file", "blob", sha];
    let fixed = git_memo::key(&git.0, root, &args);
    if let Some(known) = fixed.as_deref().and_then(git_memo::recall) {
        return Ok(known);
    }
    let out = spawn_cmd(&git.0)
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| format!("git cat-file failed to start: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "git cat-file failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if let Some(key) = fixed {
        git_memo::keep(key, &out.stdout);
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
    let mut dirty = shared_dirty_paths(git, root, pathspec)?;
    for marker in req_marker_holds(git, root, &dirty)? {
        held.extend(edit_clocks::ledger_locations(&marker));
        held.insert(marker);
    }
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
                // plumb_pathspec excludes branch-local managed files from
                // recovery. Do not manufacture a missing shared baseline.
                if recovered_marker.is_some()
                    && MANAGED_ROOT_FILES.contains(&rel.as_str())
                    && wt_clock.is_none()
                {
                    return Ok(());
                }
                if needs_no_clock(&rel) && wt_clock.is_none() {
                    return Ok(());
                }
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

/// Rules and the codex mirror: only the owner publishes them, so there is never
/// a dispute for a clock to settle. The independent start of a chronology and
/// its recovery leave them out, and a missing journal is not a gap (T-000348).
fn needs_no_clock(path: &str) -> bool {
    [SKILLS_DIR, CODEX_DIR]
        .iter()
        .any(|dir| path.strip_prefix(dir).is_some_and(|p| p.starts_with('/')))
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
    /// What this pass may publish.
    pathspec: &'a [String],
}

impl SharedPlan<'_> {
    /// T-000354: the journal directory is shared as a whole, the files are not.
    /// A participant used to publish the journals of the owner's rules without
    /// the rules, and dev then described content it did not have.
    fn carries(&self, path: &str) -> bool {
        self.pathspec.iter().any(|allowed| {
            path.strip_prefix(allowed.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    }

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
/// What a commit carries never changes, so the answer is kept.
fn protocol_blob(git: &GitBinary, root: &Path, rev: &str) -> Result<Option<String>, String> {
    let key = (root.to_path_buf(), rev.to_owned());
    if let Some(known) = PROTOCOL_BLOBS.lock().unwrap().get(&key) {
        return Ok(known.clone());
    }
    let blob = protocol_at(git, root, rev)?.map(|(oid, _)| oid);
    if is_full_oid(rev) {
        PROTOCOL_BLOBS.lock().unwrap().insert(key, blob.clone());
    }
    Ok(blob)
}

type ProtocolBlobs = HashMap<(PathBuf, String), Option<String>>;
static PROTOCOL_BLOBS: LazyLock<Mutex<ProtocolBlobs>> = LazyLock::new(Default::default);

/// Look `protocol_blob` up for many commits in one process (T-000347). Only
/// plain answers are kept; anything unusual is left to the individual probe.
fn prime_protocol_blobs(git: &GitBinary, root: &Path, revs: &[&str]) -> Result<(), String> {
    let wanted: BTreeSet<&str> = {
        let known = PROTOCOL_BLOBS.lock().unwrap();
        revs.iter()
            .copied()
            .filter(|rev| is_full_oid(rev))
            .filter(|rev| !known.contains_key(&(root.to_path_buf(), rev.to_string())))
            .collect()
    };
    if wanted.is_empty() {
        return Ok(());
    }
    let input: String = wanted
        .iter()
        .map(|rev| format!("{rev}\n{rev}:{PROTOCOL_PATH}\n"))
        .collect();
    let out = run_with_stdin(
        git,
        root,
        &["cat-file", "--batch-check"],
        input.into_bytes(),
    )?;
    let report = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<_> = report.lines().collect();
    if !out.status.success() || lines.len() != 2 * wanted.len() {
        return Ok(());
    }
    let mut verified: HashMap<&str, bool> = HashMap::new();
    for (rev, pair) in wanted.into_iter().zip(lines.chunks(2)) {
        // An absent path and an unreadable commit look alike without this.
        if !pair[0].starts_with(&format!("{rev} commit ")) {
            continue;
        }
        let blob = if pair[1].ends_with(" missing") {
            None
        } else {
            let Some((sha, _)) = pair[1].split_once(" blob ") else {
                continue;
            };
            let valid = match verified.get(sha) {
                Some(valid) => *valid,
                None => {
                    let valid =
                        protocol_blob(git, root, rev).ok().flatten().as_deref() == Some(sha);
                    verified.insert(sha, valid);
                    valid
                }
            };
            if !valid {
                continue;
            }
            Some(sha.to_owned())
        };
        PROTOCOL_BLOBS
            .lock()
            .unwrap()
            .insert((root.to_path_buf(), rev.to_owned()), blob);
    }
    Ok(())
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
        // What a removed participant wrote is still theirs.
        .chain(structure.former.iter().map(|p| &p.login))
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
    let owner_tip = git_sync::rev_parse(git, root, &remote_ref(&structure.main.dev_branch))?;
    let verify = |tip: &str, scope| {
        edit_history::verify_snapshot(
            git,
            root,
            tip,
            scope,
            enrolled_editors(structure),
            origin,
            proofs,
            owner_tip.as_deref(),
            false,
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

pub(super) fn chronology_wait(reason: impl std::fmt::Display) -> String {
    format!("{MIRROR_WAIT}{reason}")
}

fn chronology_proof(reason: String) -> String {
    if reason.starts_with(MIRROR_WAIT) {
        reason
    } else {
        format!("{MIRROR_PROOF}{reason}")
    }
}

pub(super) fn is_chronology_wait(reason: &str) -> bool {
    reason.starts_with(MIRROR_WAIT) || reason.contains(edit_history::REPLAY_PENDING)
}

pub(crate) fn mirror_issue(repo: &Repository, reason: &str) -> Option<SyncIssue> {
    if let Some(branch) = reason.strip_prefix(MIRROR_BRANCH) {
        Some(repo_issue(Code::SharedCheckoutBranch, repo).target(branch))
    } else if is_chronology_wait(reason) {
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
    let branch = current_branch(git, root)?.ok_or_else(|| {
        chronology_wait("detached checkout; run shared sync from an enrolled branch")
    })?;
    if is_enrolled_branch(structure, &branch) {
        Ok(())
    } else {
        Err(chronology_wait(format!(
            "{branch}: checkout is not an enrolled shared branch"
        )))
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
    // A direct published edit can precede its ordinary ledger repair. Never
    // substitute a union winner for a file missing from this particular tip.
    pub replayed: BTreeMap<String, BTreeMap<String, edit_clocks::ClockEntry>>,
}

impl ReqClosureSnapshot {
    pub(super) fn file_clock(
        &self,
        tip: &str,
        path: &str,
    ) -> Result<Option<crate::sync::edit_clocks::ClockEntry>, String> {
        if let Some(files) = self.replayed.get(tip) {
            return Ok(files.get(path).cloned());
        }
        let (_, ledger) = pinned_mirror_file(&self.git, &self.root, tip, path)?;
        Ok(ledger.and_then(|ledger| ledger.get(edit_clocks::FILE_KEY).cloned()))
    }

    pub(super) fn winner(&self, path: &str) -> Result<Option<edit_clocks::ClockEntry>, String> {
        let mut winner = None;
        for tip in self.tips.values().collect::<BTreeSet<_>>() {
            if let Some(entry) = self.file_clock(tip, path)? {
                if entry.is_quarantined(unix_now()) {
                    return Err(chronology_wait(format!("{path}: quarantined REQ revision")));
                }
                winner = Some(match winner {
                    None => entry,
                    Some(old) => edit_clocks::pick_winner(&old, &entry).clone(),
                });
            }
        }
        Ok(winner.filter(|e| !e.del))
    }
}

/// A mirror may run while the checkout is behind the published epoch. A
/// marker here is only a veto; it cannot authorize any write or deletion.
pub(super) fn disputed_req_paths(
    db: &AppDb,
    repo: &Repository,
    root: &Path,
) -> Result<BTreeSet<String>, String> {
    let mut held = BTreeSet::new();
    if !is_git_repo(root) {
        return Ok(held);
    }
    let git = crate::git_ops::cached_git().ok_or("Git unavailable for REQ history")?;
    let branch = ss::read_shared_import(db, repo.id)
        .pinned_dev_branch
        .or_else(|| own_branch_of(db, repo.id));
    let mut markers = BTreeSet::new();
    for rev in branch
        .as_deref()
        .map(remote_ref)
        .into_iter()
        .chain(["HEAD".into()])
    {
        if let Some(tip) = git_sync::rev_parse(&git, root, &rev)? {
            if let Some((marker, protocol)) = protocol_at(&git, root, &tip)? {
                if markers.insert(marker) {
                    if let Some(disputes) = protocol.disputed_reqs {
                        held.extend(edit_history::req_hold_paths(&disputes.bodies)?);
                    }
                }
            }
        }
    }
    if markers.is_empty() && shared_pass_requires_chronology() {
        return Err(chronology_wait(
            "awaiting initial REQ history before mirroring",
        ));
    }
    Ok(held)
}

pub(super) fn req_closure_snapshot(
    db: &AppDb,
    repo: &Repository,
    root: &Path,
    files: &[String],
) -> Result<ReqClosureSnapshot, String> {
    let git = crate::git_ops::cached_git().ok_or("cannot check REQ closure: git unavailable")?;
    let github = repo.github_name.as_deref().ok_or("missing REQ origin")?;
    maintenance::verify_origin_urls(&git, root, github)?;
    let (published, tips) = maintenance::require_published_refs(db, &git, repo, root)?;
    if files
        .iter()
        .any(|path| published.origin.held.contains(path))
    {
        return Err(chronology_wait(
            "disputed initial REQ is held on its enrolled branch",
        ));
    }
    let verify = |tip: &str| {
        verify_recovered_input_with_proofs(
            &git,
            root,
            tip,
            &published.marker,
            files.to_vec(),
            &published.structure,
            &published.origin,
            &published.heads,
        )
    };
    let mut replayed = BTreeMap::new();
    for tip in published.heads.iter().collect::<BTreeSet<_>>() {
        if files.is_empty() || verify(tip).is_ok() {
            continue;
        }
        let mut replay = edit_history::published_files(
            &git,
            root,
            tip,
            BTreeSet::from([tip.clone()]),
            files.to_vec(),
            enrolled_editors(&published.structure),
            &published.origin,
        )?;
        let tree = ls_tree_with_modes(&git, root, tip, files)?;
        let mut checked = BTreeMap::new();
        for path in files {
            let Some(proof) = replay.remove(path) else {
                if !tree.contains_key(path) {
                    continue;
                }
                return Err(chronology_wait(format!("{path}: missing REQ history")));
            };
            let Some(proof) = proof else {
                return Err(chronology_wait(format!("{path}: disputed REQ history")));
            };
            match (tree.get(path), proof.content) {
                (Some((mode, oid)), Some((id, bytes)))
                    if matches!(mode.as_str(), "100644" | "100755")
                        && *oid == id
                        && !proof.clock.del
                        && proof.clock.h == edit_clocks::value_hash(&bytes) => {}
                (None, None) if proof.clock.del => {}
                _ => {
                    return Err(chronology_wait(format!(
                        "{path}: awaiting REQ clock repair"
                    )))
                }
            }
            checked.insert(path.clone(), proof.clock);
        }
        replayed.insert(tip.clone(), checked);
    }
    // Only the disk writer needs an enrolled checkout with a matching
    // protocol. A stale or unrelated HEAD never supplies closure evidence.
    let head = git_sync::rev_parse(&git, root, "HEAD")?.unwrap_or_default();
    let branch = current_branch(&git, root)?.unwrap_or_default();
    let own_checkout = db.github_login().is_some_and(|login| {
        (ss::logins_equal(&login, &published.structure.main.login)
            && same_branch(&branch, &published.structure.main.dev_branch))
            || published
                .structure
                .participants
                .iter()
                .any(|p| ss::logins_equal(&login, &p.login) && same_branch(&branch, &p.branch))
    }) && repo_ready(&git, root)
        && require_committed_worktree_marker(&git, root).is_ok()
        && protocol_blob(&git, root, &head).ok().flatten().as_ref() == Some(&published.marker)
        && (!published.origin.compact() || require_compact_addresses(&git, root, &head).is_ok())
        && (files.is_empty() || verify(&head).is_ok());
    if maintenance::pin_enrolled(&git, root, &published.structure)? != tips {
        return Err(chronology_wait(
            "enrolled refs moved during REQ closure proof",
        ));
    }
    Ok(ReqClosureSnapshot {
        git,
        root: root.to_path_buf(),
        head,
        tips,
        own_checkout,
        replayed,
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
pub(crate) fn authored_req_marker(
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
    let clocked = !artifact.is_some_and(needs_no_clock);
    let ours_required = clocked
        && active.0
        && artifact.is_some_and(|rel| ctx.ours.sha(rel).is_some() || ctx.base.contains_key(rel));
    let theirs_required = clocked
        && active.1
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
        all.retain(|path| !origin.held.contains(path));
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
            || compact && artifact.is_some_and(|p| !ctx.carries(p))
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

pub(super) fn worktree_commit_on_tip(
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
        pathspec,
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
    network_git: Option<GitBinary>,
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
    /// The fetched branches are fresh: `git fetch` succeeded in this pass or a
    /// moment before it.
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
    requested_project: Option<i64>,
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
    /// Findings about the pass as a whole, not about one repo.
    issues: Vec<SyncIssue>,
    busy: BTreeSet<i64>,
}

impl SharedSync {
    pub fn empty() -> Self {
        SharedSync {
            passes: Vec::new(),
            requested_project: None,
            handled: HashSet::new(),
            canon_changed: Vec::new(),
            admin_checks: Vec::new(),
            issues: Vec::new(),
            busy: BTreeSet::new(),
        }
    }

    /// T-000327: the installed Git cannot serve shared mode. A known shared
    /// repo is left alone, but stays out of the ordinary auto-commit.
    fn skip_for_old_git(&mut self, repo_id: i64, version: &str, requested: bool) {
        self.handled.insert(repo_id);
        if requested && self.issues.is_empty() {
            self.issues
                .push(SyncIssue::new(Code::GitTooOld, "Git").detail(version));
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

#[cfg(test)]
thread_local! {
    static TEST_NET_INTERVAL: std::cell::Cell<Duration> = const {
        std::cell::Cell::new(Duration::ZERO)
    };
}

#[cfg(test)]
pub(super) fn with_recent_fetch<R>(repo_id: i64, root: &Path, run: impl FnOnce() -> R) -> R {
    assert!(net_slot(NetKind::Fetch, repo_id, root, Duration::ZERO));
    let prior = TEST_NET_INTERVAL.replace(Duration::from_secs(3600));
    let result = run();
    TEST_NET_INTERVAL.set(prior);
    result
}

/// Minimum time between two fetches (and between two pushes) of one repo, so
/// two project syncs in the same tick do not redo the network work.
fn min_net_interval() -> Duration {
    #[cfg(test)]
    return TEST_NET_INTERVAL.get();
    #[cfg(not(test))]
    Duration::from_secs(30)
}

type NetKey = (NetKind, i64, String);

/// When each slot was taken last, and whether that use is known to have worked.
static NET_SLOTS: LazyLock<Mutex<HashMap<NetKey, (Instant, bool)>>> =
    LazyLock::new(Default::default);

fn net_key(kind: NetKind, repo_id: i64, root: &Path) -> NetKey {
    (kind, repo_id, root.to_string_lossy().into_owned())
}

/// True (and the slot is taken) when `interval` has passed since the last slot
/// of this kind for this repo.
fn net_slot(kind: NetKind, repo_id: i64, root: &Path, interval: Duration) -> bool {
    let mut slots = NET_SLOTS.lock().unwrap();
    let now = Instant::now();
    match slots.get(&net_key(kind, repo_id, root)) {
        Some((at, _)) if now.duration_since(*at) < interval => false,
        _ => {
            slots.insert(net_key(kind, repo_id, root), (now, false));
            true
        }
    }
}

/// `git fetch` of the repo's branches; whoever finds the slot taken learns from
/// it that the branches are fresh.
fn fetch_noted(git: &GitBinary, repo_id: i64, root: &Path) -> Result<(), git_sync::NetError> {
    git_sync::fetch_shared_heads(git, root)?;
    note_fetched(repo_id, root);
    Ok(())
}

fn note_fetched(repo_id: i64, root: &Path) {
    let key = net_key(NetKind::Fetch, repo_id, root);
    if let Some((_, worked)) = NET_SLOTS.lock().unwrap().get_mut(&key) {
        *worked = true;
    }
}

/// The list of GitHub's branches in this checkout is complete: a branch that
/// is not there does not exist. A failed or interrupted fetch proves nothing.
fn branches_received(root: &Path) -> bool {
    let root = root.to_string_lossy();
    let slots = NET_SLOTS.lock().unwrap();
    slots
        .iter()
        .any(|((kind, _, at), (_, worked))| *kind == NetKind::Fetch && *at == root && *worked)
}

/// The slot was refused because the branches have just been received: there is
/// nothing to ask GitHub for (T-000360). A fetch that failed is no such reason.
fn just_fetched(repo_id: i64, root: &Path, interval: Duration) -> bool {
    let slots = NET_SLOTS.lock().unwrap();
    slots
        .get(&net_key(NetKind::Fetch, repo_id, root))
        .is_some_and(|(at, worked)| *worked && at.elapsed() < interval)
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
        .filter(|i| inoutbox_ignore::is_diagnostic(i) || !previous.contains(&fingerprint(i)))
        .collect()
}

/// Both publication passes enumerate the same worktree. The caller holds
/// the policy guard; this read-only probe must not try to acquire it again.
pub(super) fn inoutbox_ignore_issues(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
) -> Vec<SyncIssue> {
    inoutbox_ignore::diagnose(db, git, repo)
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
        let reason = d
            .strip_prefix(MIRROR_WAIT)
            .or_else(|| d.strip_prefix(MIRROR_PROOF))
            .unwrap_or(&d);
        let (file, text) = match reason.split_once(": ") {
            Some((f, t)) if f.starts_with("docs/") || f.contains(".sdh/") => {
                (Some(f.to_string()), t)
            }
            _ => (None, d.as_str()),
        };
        // Retry consumers need the original reason prefix; diagnostics also
        // need the affected path, even for a quiet wait.
        let mut issue = mirror_issue(&pass.repo, &d)
            .unwrap_or_else(|| repo_issue(Code::SharedClockDegraded, &pass.repo).detail(text));
        if issue.target.is_none() {
            issue.target = file;
        }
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

pub(super) fn commits_are_ours(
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
    /// The repository's own Sync button needs a fresh owner ref.
    Explicit,
}

/// Phase A for the project and its local server/microservice REQ counterparts,
/// plus a throttled probe of role-less foreign repos.
fn shared_pass_requires_chronology() -> bool {
    #[cfg(test)]
    return maintenance::FIXTURE_WRITER_VERSION.with(|v| v.borrow().is_some());
    #[cfg(not(test))]
    true
}

#[cfg(test)]
pub fn run_phase_a(db: &AppDb, git: Option<&GitBinary>, project_id: Option<i64>) -> SharedSync {
    run_phase_a_observed(db, git, project_id, None, false, &|_| {})
}

pub(super) fn run_phase_a_observed(
    db: &AppDb,
    git: Option<&GitBinary>,
    project_id: Option<i64>,
    focus_repo: Option<i64>,
    explicit: bool,
    observe: &dyn Fn(super::ProjectSyncObservation),
) -> SharedSync {
    run_phase_a_with(
        db,
        git,
        project_id,
        false,
        None,
        focus_repo,
        explicit,
        shared_pass_requires_chronology(),
        observe,
    )
}

#[cfg(test)]
pub(super) fn run_phase_a_with_chronology(
    db: &AppDb,
    git: &GitBinary,
    project_id: i64,
) -> SharedSync {
    run_phase_a_with(
        db,
        Some(git),
        Some(project_id),
        false,
        None,
        None,
        false,
        true,
        &|_| {},
    )
}

/// Phase A for undiscovered foreign repos and unassigned pending helpers, the probe
/// of the sidebar "Sync" button. The user pressed the button on purpose, so the
/// 10-minute probe throttle is bypassed (the slot is still taken, so the
/// automatic probe of a project sync does not repeat it right away).
pub fn probe_role_less(db: &AppDb, git: Option<&GitBinary>) -> SharedSync {
    probe_shared_candidates(db, git, None)
}

pub(super) fn probe_shared_candidates(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo_id: Option<i64>,
) -> SharedSync {
    run_phase_a_with(
        db,
        git,
        None,
        true,
        repo_id,
        None,
        false,
        shared_pass_requires_chronology(),
        &|_| {},
    )
}

fn run_phase_a_with(
    db: &AppDb,
    git: Option<&GitBinary>,
    project_id: Option<i64>,
    force_probe: bool,
    probe_repo: Option<i64>,
    focus_repo: Option<i64>,
    explicit: bool,
    require_chronology: bool,
    observe: &dyn Fn(super::ProjectSyncObservation),
) -> SharedSync {
    use super::{ProjectSyncObservation, ProjectSyncStage};
    let mut sync = SharedSync::empty();
    sync.requested_project = project_id;
    let Some(git) = git else {
        return sync;
    };
    let mut repos = match db.list_all_repos() {
        Ok(r) => r,
        Err(_) => return sync,
    };
    if let Some(id) = focus_repo {
        if let Some(index) = repos.iter().position(|repo| repo.id == id) {
            repos[..=index].rotate_right(1);
        }
    }
    let req_neighbors = project_id
        .map(|id| super::project_sync::local_req_git_neighbors(db, id))
        .unwrap_or_default();
    let login = db.github_login();
    let old_git = git.too_old_for_shared();
    let now = unix_now();
    let mut checked_focus = false;
    for mut repo in repos {
        if probe_repo.is_some_and(|id| id != repo.id) {
            continue;
        }
        let Some(gh) = repo.github_name.clone() else {
            continue;
        };
        let Some(lp) = repo.local_path.clone() else {
            continue;
        };
        let in_scope = project_id.is_some()
            && (repo.project_id == project_id || req_neighbors.contains(&repo.id));
        // Leave portfolio discovery and unrelated teardown to unfocused
        // passes. Even inspecting another checkout can wait on its worker.
        if focus_repo.is_some() && !in_scope {
            continue;
        }
        let mut root = PathBuf::from(&lp);
        if !is_git_repo(&root) {
            continue;
        }
        if checked_focus && in_scope {
            observe(ProjectSyncObservation::Stage(
                ProjectSyncStage::RelatedRepos,
            ));
            checked_focus = false;
        }
        if focus_repo == Some(repo.id) {
            checked_focus = true;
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
            let _g = match guard.try_lock() {
                Ok(lock) => lock,
                Err(_) if focus_repo == Some(repo.id) => {
                    observe(ProjectSyncObservation::Stage(
                        ProjectSyncStage::WaitingForRepo,
                    ));
                    let lock = guard.lock().unwrap();
                    observe(ProjectSyncObservation::Stage(ProjectSyncStage::SharedRefs));
                    lock
                }
                Err(_) if project_id.is_some() => {
                    sync.handled.insert(repo.id);
                    sync.busy.insert(repo.id);
                    continue;
                }
                Err(_) => guard.lock().unwrap(),
            };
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
        // T-000345: nothing may be published, so nothing is prepared either.
        if is_shared_state(&state)
            && in_scope
            && old_git.is_none()
            && public_hold::still_held(db, git, &repo, &root)
        {
            sync.handled.insert(repo.id);
            continue;
        }
        if state.shared_mode {
            if !in_scope {
                continue;
            }
            if let Some(version) = &old_git {
                sync.skip_for_old_git(repo.id, version, true);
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
                Some(if explicit {
                    FetchMode::Explicit
                } else {
                    FetchMode::Always
                }),
                require_chronology,
                &|id| observe(ProjectSyncObservation::OwnerFetched(id)),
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
        if ss::repo_owner_is(&gh, login) {
            continue;
        }
        let known = state.shared_role.is_some();
        // A shared topology can enroll this checkout without assigning
        // a local project. Its own card still needs a fresh contributor pass.
        let explicit_probe = probe_repo == Some(repo.id);
        let pending_probe = force_probe
            && repo.project_id.is_none()
            && state.shared_role.as_deref() == Some("pending");
        if known && !in_scope && !explicit_probe && !pending_probe {
            continue;
        }
        if let Some(version) = &old_git {
            // A status without a role is a structure that was found and
            // refused, maybe in another project. An ordinary foreign clone
            // keeps its auto-commit.
            if known || state.shared_status.is_some() {
                sync.skip_for_old_git(repo.id, version, known || in_scope || explicit_probe);
            }
            continue;
        }
        // A repo that was shared and is not any more may still have a clean-up to
        // finish (the contributor's own branch still tracks `.sdh/`): that is read
        // from facts and retried on every sync, not on the probe's schedule.
        if !known
            && in_scope
            && ss::read_shared_import(db, repo.id)
                .pinned_dev_branch
                .is_some()
        {
            let mut pass = new_pass(&repo, &root, login);
            let scoped_git = git_sync::github::for_repo(git, db, &repo, login);
            let git = &scoped_git;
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
        let mode = if probe_repo.is_some() || (explicit && in_scope && known) {
            FetchMode::Explicit
        } else if known {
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
        network_git: None,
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

/// `git fetch origin`, unless this repo was fetched less than 30 s ago: the
/// background check shares the slot and takes it as often as it can.
fn fetch_into(git: &GitBinary, pass: &mut RepoPass, mode: FetchMode) {
    let interval = if mode == FetchMode::Explicit {
        Duration::ZERO
    } else {
        min_net_interval()
    };
    if !net_slot(NetKind::Fetch, pass.repo.id, &pass.root, interval) {
        pass.fetched = just_fetched(pass.repo.id, &pass.root, interval);
        return;
    }
    let guard = specs_policy_guard(pass.repo.id);
    let _hold = guard.lock().unwrap();
    match fetch_noted(git, pass.repo.id, &pass.root) {
        Ok(()) => {
            pass.fetched = true;
            pass.force_push_slot |= mode == FetchMode::Explicit;
        }
        Err(e) => {
            pass.net_ok = false;
            if mode != FetchMode::Probe {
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
    let scoped_git = git_sync::github::for_repo(git, db, repo, &login);
    let git = &scoped_git;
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
        None,
        require_chronology,
        &|_| {},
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
    fetch_mode: Option<FetchMode>,
    require_chronology: bool,
    owner_fetched: &dyn Fn(i64),
) -> RepoPass {
    let mut pass = new_pass(repo, root, login);
    let scoped_git = git_sync::github::for_repo(git, db, repo, login);
    pass.network_git = Some(scoped_git.clone());
    let git = &scoped_git;
    pass.require_chronology = require_chronology;
    let gh = repo.github_name.clone().unwrap_or_default();
    pass.role = Some(Role::Main);
    pass_role_transition(&mut pass, db, Some("main"), gen0);
    let expected = gen0 + u64::from(pass.own_bumps);
    let owner_branch = own_branch_of(db, repo.id);
    if let Some(branch) = &owner_branch {
        if let Err(e) = remember_published_owner_branch(db, git, repo.id, root, branch, expected) {
            pass.note(SharedStatus::FetchFailed, e);
            return pass;
        }
    }
    if let Some(mode) = fetch_mode {
        fetch_into(git, &mut pass, mode);
        if pass.fetched && owner_branch.is_some() && lifecycle_is_current(repo.id, root, expected) {
            owner_fetched(repo.id);
        }
    } else {
        pass.fetched = true;
        pass.force_push_slot = true;
    }
    register_driver(git, &mut pass, expected);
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
    let scoped_git = git_sync::github::for_repo(git, db, repo, login);
    pass.network_git = Some(scoped_git.clone());
    let git = &scoped_git;
    pass.require_chronology = require_chronology;
    if mode == FetchMode::Explicit && require_chronology {
        let guard = specs_policy_guard(repo.id);
        let _hold = guard.lock().unwrap();
        if !lifecycle_is_current(repo.id, root, gen0) {
            return None;
        }
        if let Err(error) = maintenance::remember_join_probe(db, git, &pass) {
            pass.issue(
                repo_issue(Code::ManagedFileFailed, repo)
                    .target(REQUESTS_REL_DIR)
                    .detail(error),
            );
        }
    }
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
            if mode != FetchMode::Probe {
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
            if !pass.net_ok {
                return Some(pass);
            }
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
                    if pass.fetched {
                        let _ = maintenance::cancel_enrollment(db, repo.id);
                    }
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
                if s.topology.is_some()
                    && ss::derive_role(Some(&s), Some(login)) == Some(Role::Contributor)
                    || super::topology::has_source(db, repo.id).unwrap_or(false)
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
                            if super::topology::observe(
                                db,
                                git,
                                repo,
                                root,
                                &s.main.dev_branch,
                                &tip,
                                login,
                            )? {
                                bump_lifecycle_generation(repo.id, root);
                                pass.own_bumps += 1;
                                pass.repo =
                                    db.get_repository(repo.id).map_err(|e| e.to_string())?;
                            }
                            Ok::<(), String>(())
                        })()
                    } else {
                        Ok(())
                    };
                    if let Err(e) = result {
                        let _ = super::topology::unavailable(db, repo.id, &e);
                        let code = if e.starts_with(super::topology::ANCHOR_FETCH_FAILED)
                            || e == super::topology::SOURCE_ADVANCED
                        {
                            Code::SharedFetchFailed
                        } else {
                            Code::ManagedFileFailed
                        };
                        pass.issue(
                            repo_issue(code, repo)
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
                if ss::derive_role(Some(&s), Some(login)) == Some(Role::Contributor) {
                    if let Err(e) = inherited_peers::apply(db, repo.id, &s) {
                        pass.issue(
                            repo_issue(Code::ManagedFileFailed, repo)
                                .target(STRUCTURE_REL_PATH)
                                .detail(e),
                        );
                    }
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
            pass.own_branch = own_branch_of(db, repo.id);
            if role == Role::Pending && pass.require_chronology {
                if pass.own_branch.is_none() {
                    pass.note(SharedStatus::NoOwnBranch, "");
                }
                pass.structure = Some(s);
                let guard = specs_policy_guard(repo.id);
                let _hold = guard.lock().unwrap();
                if lifecycle_is_current(repo.id, root, expected) {
                    match maintenance::send_pending_join(
                        db,
                        git,
                        &pass,
                        mode == FetchMode::Explicit,
                    ) {
                        Ok(true) => pass.note(SharedStatus::PendingApproval, ""),
                        Ok(false) if maintenance::removed(git, &pass) => {
                            pass.note(SharedStatus::Removed, "")
                        }
                        Ok(false) => {}
                        Err(e) => {
                            let code = if ["Auth: ", "Network: ", "Timeout: "]
                                .iter()
                                .any(|kind| e.starts_with(kind))
                            {
                                Code::SharedPushFailed
                            } else {
                                Code::ManagedFileFailed
                            };
                            pass.issue(repo_issue(code, repo).target(REQUESTS_REL_DIR).detail(e));
                        }
                    }
                }
                return Some(pass);
            }
            register_driver(git, &mut pass, expected);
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
    let login = db.github_login().unwrap_or_default();
    let git = &git_sync::github::for_repo(git, db, repo, &login);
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
    if public_hold::held(db, repo.github_name.as_deref()) {
        return match public_hold::publish_removal(git, root, &branches, &login) {
            Ok(()) => {
                let _ = clear_disabling_locked(db, repo.id, root);
                None
            }
            Err(e) => {
                pass.note(SharedStatus::PushFailed, e);
                Some(pass)
            }
        };
    }
    let sdh = sdh_tracked_paths();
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

/// What the published branches need before anybody can rely on them.
#[derive(Clone, Default)]
struct HistoryRepair {
    pinned: BTreeMap<String, String>,
    /// Commits ready to publish: the next tip, its branch, the tip it replaces.
    updates: Vec<(String, String, String)>,
    /// What stays without a proof.
    diagnostic: Option<String>,
}

/// Reconcile published snapshots before the usual merge/import path.
/// A repair is a fast-forward on each fetched branch, not a publication of
/// the local checkout. The next pass consumes those commits normally.
fn repair_published_history(
    db: &AppDb,
    git: &GitBinary,
    pass: &mut RepoPass,
) -> Result<bool, String> {
    let repair = plan_history_repair(db, git, pass)?;
    let root = &pass.root;
    if repair.updates.is_empty() {
        return repair.diagnostic.map_or(Ok(false), Err);
    }
    for (branch, tip) in &repair.pinned {
        if git_sync::rev_parse(git, root, &remote_ref(branch))?.as_deref() != Some(tip.as_str()) {
            return Err(format!(
                "{branch}: history changed while preparing repair; retry after fetch"
            ));
        }
    }
    let refs: Vec<_> = repair
        .updates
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
    if let Some(e) = repair.diagnostic {
        report_clock_diags(pass, vec![e]);
        pass.activation_hold = true;
    }
    Ok(true)
}

/// Reads commits and adds Git objects, moves nothing: no repository lock is
/// needed. A long history is read one portion per call.
fn plan_history_repair(
    db: &AppDb,
    git: &GitBinary,
    pass: &RepoPass,
) -> Result<HistoryRepair, String> {
    let nothing = || Ok(HistoryRepair::default());
    if !pass.fetched || !pass.net_ok || pass.role != Some(Role::Main) {
        return nothing();
    }
    let Some(structure) = pass.structure.as_ref() else {
        return nothing();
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
        return nothing();
    }
    let Some(dev) = git_sync::rev_parse(git, root, &remote_ref(dev_branch))? else {
        return nothing();
    };
    let Some(marker) = protocol_blob(git, root, &dev)? else {
        return nothing();
    };
    let mut protocol = crate::sync::edit_clocks::parse_protocol(&cat_blob(git, root, &marker)?)?;
    let v2 = protocol.chronology >= RECOVERED_CHRONOLOGY_VERSION;
    if !v2 && !history_replay_available(git, root, &dev, &structure.main.login)? {
        return nothing();
    }
    let trusted = activation_structure(db, git, &pass.repo, root, &dev, structure)?;
    let mut pinned = maintenance::pin_enrolled(git, root, &trusted)?;
    pinned.insert(dev_branch.clone(), dev.clone());
    for branch in pinned.keys() {
        if !pass.recipients.iter().any(|b| same_branch(b, branch)) {
            return Err(format!(
                "{branch}: enrolled branch is not an authorized repair recipient"
            ));
        }
    }
    let origin =
        edit_history::ActivationOrigin::find(git, root, &dev, &marker, &trusted.main.login)?;
    let blockers = if v2 {
        Vec::new()
    } else {
        history_version_blockers(git, root, &trusted, &pinned)?
    };
    let enrolled = enrolled_editors(&trusted);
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
    // The same published tips need the same repair. Without this every sync
    // had to keep, or read again, the whole history just to learn that there
    // is nothing to do (T-000352), or what stands in the way (T-000361).
    type Settled = (
        PathBuf,
        BTreeMap<String, String>,
        Vec<String>,
        BTreeSet<String>,
        edit_history::ActivationOrigin,
    );
    type Plans = HashMap<Settled, (HistoryRepair, Instant)>;
    static SETTLED: LazyLock<Mutex<Plans>> = LazyLock::new(Default::default);
    const MAX_SETTLED: usize = 512;
    let settled = v2.then(|| {
        (
            root.clone(),
            pinned.clone(),
            scope.clone(),
            enrolled.clone(),
            origin.clone(),
        )
    });
    if let Some(key) = &settled {
        if let Some((known, at)) = SETTLED.lock().unwrap().get(key) {
            let nothing_to_do = known.updates.is_empty() && known.diagnostic.is_none();
            if nothing_to_do || at.elapsed() < edit_history::REFUSAL_KEPT {
                return Ok(known.clone());
            }
        }
    }
    let mut holds = BTreeSet::new();
    for (branch, tip) in &pinned {
        origin.check_held_tip(git, root, Some(branch), tip)?;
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
            (upgrade || origin.compact()).then_some(dev.as_str()),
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
            updates.push((next, branch.clone(), tip.clone()));
        }
    }
    let diagnostic = (!holds.is_empty()).then(|| {
        let mut details = holds.into_iter().collect::<Vec<_>>();
        if details.iter().any(|e| e.contains(edit_history::SEED_HOLD)) {
            details.extend(blockers);
        }
        details.join("; ")
    });
    let repair = HistoryRepair {
        pinned,
        updates,
        diagnostic,
    };
    if let Some(key) = settled {
        let mut known = SETTLED.lock().unwrap();
        if known.len() >= MAX_SETTLED {
            known.clear();
        }
        known.insert(key, (repair.clone(), Instant::now()));
    }
    Ok(repair)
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
                let code = if is_chronology_wait(&e) {
                    Code::SharedChronologyDeferred
                } else {
                    Code::ManagedFileFailed
                };
                let issue = repo_issue(code, &pass.repo)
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

/// Unpublished deliveries on a branch nobody has checked out are copies of this
/// install's own files. When they cannot join the published branch, nobody can
/// resolve them by hand either: start again from the published tip, and phase B
/// delivers whatever is still missing (T-000348). Rule proposals and decisions
/// exist only in their commits, so a branch carrying those stays.
fn retire_transport(
    git: &GitBinary,
    pass: &RepoPass,
    branch: &str,
    local: &str,
    remote: &str,
    base: Option<&str>,
) -> Result<bool, String> {
    let root = &pass.root;
    let Some(base) = base.filter(|_| pass.fetched) else {
        return Ok(false);
    };
    if git_sync::transport::checkout(git, root, branch)?.is_some()
        || !commits_are_ours(
            git,
            root,
            local,
            Some(remote),
            true,
            pass.role == Some(Role::Main),
        )?
    {
        return Ok(false);
    }
    let rules = [
        rp::RULE_PROPOSALS_REL_DIR.to_owned(),
        rp::RULE_DECISIONS_REL_DIR.to_owned(),
    ];
    let carried = git_bytes(
        git,
        root,
        &["diff", "--no-renames", "--name-only", "-z", base, local],
        &rules,
    )?;
    if !carried.is_empty()
        || git_sync::rev_parse(git, root, &remote_ref(branch))?.as_deref() != Some(remote)
    {
        return Ok(false);
    }
    git_sync::transport::advance(git, root, branch, Some(local), remote)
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
                // A new chronology epoch refuses inputs of the old one.
                if base.as_deref() != Some(local)
                    && recovered_marker(git, root, remote)?.is_some()
                    && protocol_blob(git, root, local)? != protocol_blob(git, root, remote)?
                    && retire_transport(git, pass, branch, local, remote, base.as_deref())?
                {
                    return Ok(());
                }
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
                            if retire_transport(git, pass, branch, local, remote, base.as_deref())?
                            {
                                return Ok(());
                            }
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
    // One listing: asking per path started a Git process for every shared file.
    // `-t` because an existing tree or gitlink also owns a path, not only a blob.
    let listing = git_bytes(
        git,
        root,
        &["ls-tree", "-r", "-t", "-z", "--name-only", merged],
        &[],
    )?;
    let present: BTreeSet<String> = split_nul(&listing).into_iter().collect();
    for (path, (mode, sha)) in ls_tree_with_modes(git, root, remote, pathspec)?
        .into_iter()
        .filter(|(p, _)| !is_excluded_file(p) && !keep_absent.contains(p))
    {
        if present.contains(&path) {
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
        let mut out = SharedOutcome {
            issues: std::mem::take(&mut self.issues),
            busy: std::mem::take(&mut self.busy),
            ..Default::default()
        };
        for mut pass in passes {
            // T-000243 review (fourth pass): ONE guard hold covers phase B
            // AND the status settlement — a writer that flipped the repo's
            // shared state between the phases (disable / approve / enable /
            // the specs setter) cannot land between the policy work and the
            // status write.
            let guard = specs_policy_guard(pass.repo.id);
            let _guard = if self.requested_project.is_some()
                && pass.repo.project_id != self.requested_project
            {
                // A neighbour may have become busy since selection. Leave
                // both its publication and its status for a later pass.
                let Ok(hold) = guard.try_lock() else {
                    out.busy.insert(pass.repo.id);
                    continue;
                };
                hold
            } else {
                guard.lock().unwrap()
            };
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
            // Probe after render, before either form of Phase B enumeration.
            // Keep the result out of the delivery / retry state machine.
            let ignore_issues = match (stale, git, pass.role) {
                (false, Some(git), Some(Role::Main | Role::Contributor)) => {
                    inoutbox_ignore_issues(db, git, &pass.repo)
                }
                _ => vec![],
            };
            if !stale && !pass.halt {
                if let (Some(git), Some(_)) = (git, pass.role) {
                    phase_b_repo(db, git, &mut pass, !ignore_issues.is_empty());
                }
            } else if !stale && pass.activation_hold {
                let network_git = pass.network_git.clone();
                if let Some(git) = network_git.as_ref().or(git) {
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
            if let Some(project) = self.requested_project {
                if pass.require_chronology
                    && !stale
                    && !pass.cancelled
                    && pass.net_ok
                    && matches!(pass.role, Some(Role::Main | Role::Contributor))
                {
                    if issues
                        .iter()
                        .any(|i| i.code == Code::SharedChronologyDeferred)
                        || pass.halt && pass.committed
                    {
                        maintenance::defer_project(&pass, project);
                    } else if !pass.halt && pass.fetched {
                        maintenance::forget_project(pass.repo.id, project);
                        if issues.is_empty()
                            && pass.notes.is_empty()
                            && pass.role == Some(Role::Contributor)
                            && pass.repo.project_id == Some(project)
                        {
                            maintenance::complete_first_sync(db, &pass);
                        }
                    }
                }
            }
            // A presentation filter must not settle the delivery queue. An
            // incomplete replay or a newly published repair needs a new pass.
            let mut retry =
                pass.halt && pass.committed || issues.iter().any(is_rule_delivery_retry);
            out.issues
                .extend(fresh_issues(pass.repo.id, &pass.root, issues));
            if !stale && !pass.cancelled {
                out.issues.extend(ignore_issues);
            }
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
pub(super) fn plumb_pathspec(role: Role, login: &str, share_specs: bool) -> Vec<String> {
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

fn phase_b_repo(db: &AppDb, git: &GitBinary, pass: &mut RepoPass, has_ignored_messages: bool) {
    let network_git = pass.network_git.clone();
    let git = network_git.as_ref().unwrap_or(git);
    let Some(role) = pass.role else { return };
    if pass.require_chronology && role == Role::Pending {
        revalidate_pass_under_guard(db, git, pass);
        return;
    }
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
    if let Some((_, _, origin)) = &history_context {
        held_clocks.extend(origin.held.iter().cloned());
    }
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
            if origin.compact() {
                if let Err(e) = leftovers::sweep(git, &root) {
                    report_clock_diags(pass, vec![e]);
                }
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
    } else {
        match dirty_req_markers(git, &root, &pathspec) {
            Ok(markers) => {
                for marker in markers {
                    held_clocks.extend(edit_clocks::ledger_locations(&marker));
                    held_clocks.insert(marker);
                }
            }
            Err(e) => {
                pass.issue(repo_issue(Code::AutocommitFailed, &pass.repo).detail(e));
                return;
            }
        }
    }
    // A tracked child keeps the whole directory active even when Git
    // refuses `add docs/InOutBox`. Use only the visible dirty files then.
    let allowed = if held_clocks.is_empty() && !has_ignored_messages {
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
            history_context.as_ref().map(|(_, _, origin)| origin),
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
                    let tips = maintenance::pin_enrolled(git, root, structure)
                        .map_err(|e| format!("{rel}: {e}"))?;
                    changes.extend(edit_history::recovery_changes(
                        git,
                        root,
                        tip,
                        tips.into_values()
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
    origin: Option<&edit_history::ActivationOrigin>,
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
    let mut owner_protocol = pass.owner_protocol.clone();
    let authority = if let Some((_, marker)) = owner_protocol
        .as_ref()
        .filter(|_| pass.role == Some(Role::Main))
    {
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
            let published = protocol_blob(git, &root, &dev)?;
            Ok((dev, trusted, published.is_some_and(|sha| sha != *marker)))
        };
        match verify() {
            // The local owner branch can be far behind while another branch is
            // checked out. Its marker activates a repository, but never
            // replaces a published one: that rolled a participant from
            // chronology 3 back to 1.
            Ok((_, _, true)) => {
                owner_protocol = None;
                None
            }
            Ok((dev, trusted, false)) => Some((dev, trusted)),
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
        // Someone else's branch that is gone from GitHub is theirs to restore.
        let foreign = |s: &ProjectStructure| {
            let mut others = s.participants.iter();
            pass.role == Some(Role::Main) && others.any(|p| same_branch(&p.branch, &b))
        };
        if remote.is_none()
            && branches_received(&root)
            && pass.structure.as_ref().is_some_and(foreign)
        {
            continue;
        }
        fetched_tips.insert(b.clone(), remote.clone());
        if remote.as_deref() == Some(local.as_str()) {
            if owner_protocol.is_some() || req_fences.paths().next().is_some() {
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
                    Ok(None) if owner_protocol.is_some() || req_fences.paths().next().is_some() => {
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
                    Ok(None) if owner_protocol.is_some() || req_fences.paths().next().is_some() => {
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
    if let Some((dev_tip, marker)) = owner_protocol {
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
                        (fetched_tips[&branch].as_deref() != Some(&candidate)
                            || req_fences.paths().next().is_some())
                        .then_some(candidate),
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
        onto_remote.retain(|(branch, tip)| fetched_tips[branch].as_ref() != Some(tip));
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
    if let Some(origin) = origin.filter(|o| !o.held.is_empty()) {
        for (branch, candidate) in &onto_remote {
            let result = fetched_tips[branch]
                .as_deref()
                .ok_or_else(|| format!("origin/{branch}: missing destination for disputed REQs"))
                .and_then(|before| {
                    edit_history::require_held_unchanged(
                        git,
                        &root,
                        before,
                        candidate,
                        &origin.held,
                    )
                });
            if let Err(error) = result {
                report_clock_diags(pass, vec![error]);
                return;
            }
        }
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
    let paths = fences
        .paths()
        .flat_map(|path| {
            std::iter::once(path.clone()).chain(super::local_req_closure::body_for_copy(path))
        })
        .collect::<Vec<_>>();
    let staged = super::local_req_closure::staged_artifacts(git, &pass.root, &paths)?;
    for path in fences.paths() {
        let Some(body) = super::local_req_closure::body_for_copy(path) else {
            continue;
        };
        if held.contains(path)
            || held.contains(&body)
            || staged.contains(path)
            || staged.contains(&body)
        {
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
    // The candidate is already authorized by the publication planner. Check
    // its history, not the marker of an unrelated or lagging checkout.
    let github = pass
        .repo
        .github_name
        .as_deref()
        .ok_or("missing REQ origin")?;
    maintenance::verify_origin_urls(git, &pass.root, github)?;
    let (published, tips) = maintenance::require_published_refs(db, git, &pass.repo, &pass.root)?;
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
        // A late change on a different branch may now be older than the
        // persisted boundary. Never let a path-wide tombstone erase it.
        let mut conflict = false;
        for tip in tips.values().collect::<BTreeSet<_>>() {
            let (_, other) = pinned_mirror_file(git, &pass.root, tip, &path)?;
            let Some(other) = other
                .as_ref()
                .and_then(|l| l.get(edit_clocks::FILE_KEY))
                .filter(|e| !e.del && e.t <= t)
            else {
                continue;
            };
            let (_, paired) = pinned_mirror_file(git, &pass.root, tip, &body)?;
            if other.t == t
                || fences
                    .for_path(
                        &path,
                        Some(other),
                        paired.as_ref().and_then(|l| l.get(edit_clocks::FILE_KEY)),
                    )
                    .is_err()
            {
                conflict = true;
                break;
            }
        }
        if conflict {
            continue;
        }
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
    if changes.is_empty()
        || maintenance::pin_enrolled(git, &pass.root, &published.structure)? != tips
    {
        return Ok(None);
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

/// The part of a pathspec whose content the edit history decides. Rules and the
/// codex go through their owner instead: judged by history, a delivery of new
/// rules was refused for good over a journal some old version left behind
/// (T-000354).
fn history_scope(pathspec: &[String]) -> Vec<String> {
    pathspec
        .iter()
        .filter(|path| ![SKILLS_DIR, CODEX_DIR].contains(&path.as_str()))
        .cloned()
        .collect()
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
        pathspec,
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
                    history_scope(pathspec),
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
            history_scope(pathspec),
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
        .filter(|l| **l != "docs/InOutBox/")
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

/// User-section lines of the repo's own `.gitignore` that still ignore one of
/// `probes` (a file path, probed with `git check-ignore -v`). Lines of the
/// managed block are not reported (the sync rewrites it).
fn ignoring_lines(
    git: &GitBinary,
    root: &Path,
    probes: &[String],
) -> Result<Vec<IgnoreLine>, String> {
    let paths = probes.iter().map(|p| (p.clone(), false)).collect();
    let hits = inoutbox_ignore::check(git, root, &paths)?;
    let bytes = super::gitignore::read_ignore(root)?.unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let managed = super::gitignore::managed_span(&text)?;
    let lines: Vec<&str> = text.lines().collect();
    let mut found: BTreeMap<u32, String> = BTreeMap::new();
    for (source, n, pattern) in hits.into_values() {
        if source != ".gitignore" || managed.as_ref().is_some_and(|s| s.contains(&n)) {
            continue;
        }
        let text = lines
            .get((n - 1) as usize)
            .map(|l| l.to_string())
            .unwrap_or(pattern);
        found.insert(n, text);
    }
    Ok(found
        .into_iter()
        .map(|(line_no, text)| IgnoreLine { line_no, text })
        .collect())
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
    let guard = specs_policy_guard(repo_id);
    let _guard = guard.lock().unwrap();
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    // T-000227: the owner or a verified administrator only (the frontend
    // verifies the install's own login against GitHub before it asks).
    if let (Some(gh), Some(login)) = (repo.github_name.as_deref(), db.github_login()) {
        if !ss::can_enable_shared(gh, &login, &ss::AdminVerified::load(db)) {
            return Err(ss::refusal_not_owner_or_admin(&login, gh));
        }
    }
    inoutbox_ignore::preflight(db, git, &repo)
}

#[cfg(test)]
pub fn enable_shared_mode(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    remove_lines: bool,
) -> Result<(), String> {
    configure_shared_mode(db, git, repo_id, remove_lines, true)
}

#[cfg(test)]
pub(super) fn configure_shared_mode(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    remove_lines: bool,
    fixture_write_structure: bool,
) -> Result<(), String> {
    let pre = shared_mode_preflight(db, git, repo_id)?;
    if !remove_lines && !pre.blocking_lines.is_empty() {
        return Err(".gitignore still ignores shared files".into());
    }
    if enable_confirmed(db, git, repo_id, &pre.snapshot_id, fixture_write_structure)?.is_some() {
        return Err(".gitignore changed after preflight".into());
    }
    Ok(())
}

pub(crate) fn enable_confirmed(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    snapshot_id: &str,
    fixture_write_structure: bool,
) -> Result<Option<SharedPreflight>, String> {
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
    let login = db.github_login().ok_or_else(|| {
        "the GitHub login of this install is unknown - save the token again".to_string()
    })?;
    let gh = repo
        .github_name
        .clone()
        .ok_or_else(|| "shared mode needs a GitHub repository".to_string())?;
    let root = repo_root(&repo)?;
    let existing = ss::read_structure_file(&root, &gh, &ss::AdminVerified::load(db))?;
    // Validates: owner or administrator, project, dev branch.
    let built = ss::build_structure(db, repo_id, &login, existing.as_ref())?;
    // T-000243: the blocking check follows the policy being published — with
    // specs opted out the folder stays ignored and its rules are no blocker.
    if let Some(next) = inoutbox_ignore::confirm_enable(db, git, &repo, snapshot_id)? {
        return Ok(Some(next));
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
    Ok(None)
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
    let login = db.github_login().unwrap_or_default();
    let git = &git_sync::github::for_repo(git, db, &repo, &login);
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
    let held = public_hold::held(db, repo.github_name.as_deref());
    if held {
        extra = clean_recipients(participant_branches);
        extra.retain(|b| dev.as_deref().is_none_or(|d| !same_branch(d, b)));
    } else if !tracked.is_empty() {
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

    let dev = dev.filter(|_| committed || held);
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
    let sent = if held {
        // T-000345: the local branches carry commits the owner did not agree to
        // publish; only the deletion of what GitHub already has may travel.
        match public_hold::publish_removal(git, &root, &to_push, &login) {
            Ok(()) => {
                return Ok(SharedDisableResult {
                    pushed: true,
                    note: None,
                })
            }
            Err(e) => Err(e),
        }
    } else {
        git_sync::push_branches(git, &root, REMOTE, &refs).map_err(|e| e.to_string())
    };
    let failure = match sent {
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
#[cfg(test)]
pub(super) fn approve_join_request(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo_id: i64,
    login: &str,
) -> Result<ApproveJoinResult, String> {
    approve_join_request_for(db, git, repo_id, login, None)
}

pub fn approve_join_request_for(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo_id: i64,
    login: &str,
    expected_branch: Option<&str>,
) -> Result<ApproveJoinResult, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if !state.shared_mode {
        return Err("only the owner of a shared repo can approve join requests".into());
    }
    if repo.github_name.is_none() {
        return Err("the repository has no GitHub name".into());
    }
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
    #[cfg(not(test))]
    return maintenance::queue_approval(db, git, &repo, &root, &me, login, expected_branch);
    #[cfg(test)]
    {
        let _ = expected_branch;
        fixture_approve(db, git, &repo, &root, &me, login)
    }
}

/// The fixtures join in one step. The app queues the decision instead and lets
/// maintenance publish it.
#[cfg(test)]
fn fixture_approve(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo: &Repository,
    root: &Path,
    me: &str,
    login: &str,
) -> Result<ApproveJoinResult, String> {
    let gh = repo.github_name.as_deref().unwrap_or_default();
    let existing = ss::read_structure_file(root, gh, &ss::AdminVerified::load(db))?;
    let base = ss::build_structure(db, repo.id, me, existing.as_ref())?;
    let req = all_join_requests(db, git, root, repo, Some(&base.main.dev_branch))
        .into_iter()
        .find(|r| ss::logins_equal(&r.login, login))
        .ok_or_else(|| format!("no join request from {}", login))?;
    let next = ss::approve_request(&base, &req)?;
    ss::write_structure_if_changed(root, &next)?;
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
        repo,
        root,
        &base.main.dev_branch,
        &next,
        &req.login,
        me,
    );
    if !published {
        let _ = db.set_shared_status(repo.id, Some(SharedStatus::PushFailed.as_str()));
    }
    Ok(ApproveJoinResult {
        structure: next,
        published,
        note,
    })
}

pub fn queued_join_approvals(db: &AppDb, repo_id: i64) -> Vec<String> {
    let import = ss::read_shared_import(db, repo_id);
    if import
        .chronology_approval_owner
        .as_deref()
        .is_some_and(|owner| {
            !db.github_login()
                .is_some_and(|login| ss::logins_equal(owner, &login))
        })
    {
        return Vec::new();
    }
    import
        .chronology_approvals
        .into_iter()
        .map(|request| request.login)
        .collect()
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
#[cfg(test)]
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
/// Reads the baseline that an independent restart carries (T-000348).
const RESTART_MIN_VERSION: &str = "1.26.9";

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
    let mut pass = phase_a_main(
        db,
        git,
        &repo,
        &root,
        &login,
        generation,
        None,
        false,
        &|_| {},
    );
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
    let enrolled = enrolled_editors(&trusted);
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

/// Show published membership even while chronology or local edits prevent
/// checkout adoption. The worktree remains the fallback before publication.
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
    if let Some(git) = git {
        let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
        let branch = if state.shared_mode {
            own_branch_of(db, repo_id)
        } else {
            ss::read_shared_import(db, repo_id).pinned_dev_branch
        };
        if let Some(dev) = branch {
            if let Ok(Some(tip)) = git_sync::rev_parse(git, &root, &remote_ref(&dev)) {
                if let Ok(s) = trusted_owner_structure(db, git, &repo, &root, &tip) {
                    if s.main.dev_branch == dev {
                        return Ok(Some(s));
                    }
                }
            }
        }
    }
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
/// branch, plus the app version on their own enrolled branch (owner and
/// pending participants use dev). Does not fetch: the sync does.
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
        branch_missing: false,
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
            app_version: history_version(git, root, &remote_ref(&p.branch), &p.login)
                .ok()
                .flatten(),
            last_at: last.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            login: p.login.clone(),
            branch_missing: branches_received(root)
                && matches!(
                    git_sync::rev_parse(git, root, &remote_ref(&p.branch)),
                    Ok(None)
                ),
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
            branch_missing: false,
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
pub(crate) mod test_support;

#[cfg(test)]
mod tests;
