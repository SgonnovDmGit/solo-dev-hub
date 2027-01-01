//! Background half of shared sync. Only committed, fetched history enters
//! this path; the ordinary phase B remains the writer of local edits.
use super::*;
use std::sync::LazyLock;

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct ChronologyStatus {
    // The phase is a stable UI key; detail names the actual failed predicate.
    pub state: &'static str,
    pub phase: &'static str,
    pub detail: Option<String>,
}

impl ChronologyStatus {
    fn retry(phase: &'static str, detail: impl Into<String>) -> Self {
        Self {
            state: "retrying",
            phase,
            detail: Some(detail.into()),
        }
    }

    fn blocked(phase: &'static str, detail: impl Into<String>) -> Self {
        Self {
            state: "blocked",
            phase,
            detail: Some(detail.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChronologyAttempt {
    pub id: i64,
    pub known: bool,
    pub(super) root: PathBuf,
    generation: u64,
}

impl ChronologyAttempt {
    pub(super) fn for_repo(repo: &Repository, known: bool) -> Option<Self> {
        let root = PathBuf::from(
            repo.local_path
                .as_deref()
                .filter(|p| !p.trim().is_empty())?,
        );
        Some(Self {
            id: repo.id,
            known,
            generation: lifecycle_generation(repo.id, &root),
            root,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerifiedInput {
    login: String,
    pinned: BTreeMap<String, String>,
    branch: String,
    head: String,
    share_specs: bool,
    imported: BTreeMap<String, String>,
}

type Observation = (ChronologyAttempt, ChronologyStatus, Option<VerifiedInput>);

/// How long an unchanged repository keeps a refusal that took a full history
/// check. The check is a function of the pinned inputs, so repeating it every
/// half minute only burns Git processes (T-000347); the limit covers whatever
/// the key does not name, such as a push the remote refused.
const REFUSAL_TTL: Duration = Duration::from_secs(600);
static REFUSED: LazyLock<Mutex<HashMap<i64, (VerifiedInput, ChronologyStatus, Instant)>>> =
    LazyLock::new(Default::default);
static STATUS: LazyLock<Mutex<HashMap<i64, Observation>>> = LazyLock::new(Default::default);
static OUTCOMES: LazyLock<Mutex<HashMap<i64, Outcome>>> = LazyLock::new(Default::default);

/// How the last finished check of a repository ended. Unlike the status, it does
/// not flicker while the next check is running.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Outcome {
    state: &'static str,
    phase: &'static str,
    /// A long history is read in portions; this one is not finished yet.
    pub(super) reading: bool,
}

pub(super) fn last_outcome(id: i64) -> Option<Outcome> {
    OUTCOMES.lock().unwrap().get(&id).cloned()
}

fn record_outcome(id: i64, status: &ChronologyStatus) {
    let detail = status.detail.as_deref().unwrap_or_default();
    let outcome = Outcome {
        state: status.state,
        phase: status.phase,
        reading: detail.contains(edit_history::REPLAY_PENDING),
    };
    OUTCOMES.lock().unwrap().insert(id, outcome);
}

// Continue only a requested project pass, never every project discovered by
// the background timer. Different parent projects may share this checkout.
struct DeferredProject {
    root: PathBuf,
    generation: u64,
    login: String,
    github: Option<String>,
    assignment: Option<i64>,
}

static DEFERRED: LazyLock<Mutex<HashMap<(i64, i64), DeferredProject>>> =
    LazyLock::new(Default::default);

pub(super) fn defer_project(pass: &RepoPass, project: i64) {
    let Some(generation) = pass.lifecycle_gen else {
        return;
    };
    DEFERRED.lock().unwrap().insert(
        (pass.repo.id, project),
        DeferredProject {
            root: pass.root.clone(),
            generation,
            login: pass.login.clone(),
            github: pass.repo.github_name.clone(),
            assignment: pass.repo.project_id,
        },
    );
}

pub(super) fn defer_neighbor(repo: &Repository, root: &Path, login: &str, project: i64) {
    DEFERRED.lock().unwrap().insert(
        (repo.id, project),
        DeferredProject {
            root: root.to_owned(),
            generation: lifecycle_generation(repo.id, root),
            login: login.to_owned(),
            github: repo.github_name.clone(),
            assignment: repo.project_id,
        },
    );
}

/// A requested project sync waits for this repository.
pub(super) fn has_deferred(id: i64) -> bool {
    DEFERRED.lock().unwrap().keys().any(|(repo, _)| *repo == id)
}

#[cfg(test)]
pub(super) fn fixture_verified(attempt: &ChronologyAttempt) {
    let status = ChronologyStatus {
        state: "verified",
        phase: "checkout",
        detail: None,
    };
    let observation = (attempt.clone(), status, None);
    STATUS.lock().unwrap().insert(attempt.id, observation);
}

pub(super) fn forget_project(repo: i64, project: i64) {
    DEFERRED.lock().unwrap().remove(&(repo, project));
}

/// Called after releasing the repository guard. Claim each continuation once;
/// the ordinary sync rechecks the binding, authority and current refs.
pub(crate) fn resume_verified_projects(db: &AppDb, id: i64, home: Option<PathBuf>) -> bool {
    if !DEFERRED.lock().unwrap().keys().any(|(repo, _)| *repo == id)
        || maintenance_status(db, id).state != "verified"
    {
        return false;
    }
    let claimed = {
        let mut queue = DEFERRED.lock().unwrap();
        let keys: Vec<_> = queue
            .keys()
            .filter(|(repo, _)| *repo == id)
            .copied()
            .collect();
        keys.into_iter()
            .filter_map(|key| queue.remove(&key).map(|job| (key.1, job)))
            .collect::<Vec<_>>()
    };
    let mut resumed = false;
    for (project, job) in claimed {
        let Ok(repo) = db.get_repository(id) else {
            continue;
        };
        if !lifecycle_is_current(id, &job.root, job.generation)
            || repo.local_path.as_deref().map(Path::new) != Some(&job.root)
            || repo.github_name != job.github
            || repo.project_id != job.assignment
            || db.github_login().as_ref() != Some(&job.login)
            || (repo.project_id != Some(project) && !super::exchange::connected(db, project, id))
        {
            continue;
        }
        match crate::sync::project_sync::run_project_sync_pipeline(
            db,
            project,
            home.clone(),
            true,
            Some(id),
            &|_| {},
        ) {
            Ok(_) => resumed = true,
            Err(e) => eprintln!("[shared-sync] deferred project {project}: {e}"),
        }
    }
    resumed
}

pub(crate) fn maintenance_status(db: &AppDb, id: i64) -> ChronologyStatus {
    let root = db
        .get_repository(id)
        .ok()
        .and_then(|r| r.local_path)
        .map(PathBuf::from);
    let status = STATUS.lock().unwrap();
    if let Some((attempt, value, _)) = status.get(&id) {
        if root.as_ref() == Some(&attempt.root)
            && lifecycle_is_current(id, &attempt.root, attempt.generation)
        {
            return value.clone();
        }
    }
    ChronologyStatus {
        state: "retrying",
        phase: "fetch",
        detail: None,
    }
}

pub(crate) fn maintenance_candidates(db: &AppDb) -> Vec<ChronologyAttempt> {
    maintenance_candidates_at(db, unix_now())
}

fn maintenance_candidates_at(db: &AppDb, now: i64) -> Vec<ChronologyAttempt> {
    let me = db.github_login();
    db.list_all_repos()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|repo| {
            let github = repo.github_name.as_deref()?;
            let shared = db.get_shared_state(repo.id).ok()?;
            let import = ss::read_shared_import(db, repo.id);
            let known = is_shared_state(&shared) || import.pending_join_probe.is_some();
            (known
                || me
                    .as_deref()
                    .is_some_and(|login| !ss::repo_owner_is(github, login))
                    && probe_interval_elapsed(&import, now))
            .then(|| ChronologyAttempt::for_repo(&repo, known))
            .flatten()
        })
        .collect()
}

/// This is also the attempt token: two attempts for a repo never overlap,
/// including publication, adoption, import and settling the read-only status.
/// A busy repo is skipped, not queued ahead of other repositories.
pub(crate) fn run_chronology_attempt(
    db: &AppDb,
    git: &GitBinary,
    attempt: ChronologyAttempt,
) -> bool {
    run_chronology_observed(db, git, attempt, &|_| {})
}

pub(crate) fn run_chronology_observed(
    db: &AppDb,
    git: &GitBinary,
    attempt: ChronologyAttempt,
    owner_fetched: &dyn Fn(i64),
) -> bool {
    let id = attempt.id;
    attempt_with_fetch(
        db,
        git,
        attempt,
        unix_now(),
        &|git, root| {
            git_sync::fetch_shared_heads(git, root)?;
            if db.get_shared_state(id).is_ok_and(|s| s.shared_mode) {
                owner_fetched(id);
            }
            Ok(())
        },
        &|_| {},
        &crate::startup::let_foreground_finish,
    )
}

#[cfg(test)]
pub(in crate::sync) fn fixture_maintain_at_version(
    db: &AppDb,
    git: &GitBinary,
    id: i64,
    version: &str,
) -> bool {
    let _guard = fixture_writer_version_guard(version);
    maintain_chronology(db, git, id)
}

#[cfg(test)]
thread_local! {
    pub(super) static FIXTURE_WRITER_VERSION: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(in crate::sync) fn fixture_writer_version_guard(version: &str) -> impl Drop {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FIXTURE_WRITER_VERSION.with(|v| v.replace(self.0.take()));
        }
    }
    Restore(
        FIXTURE_WRITER_VERSION
            .with(|v| v.replace(Some(format!("{{\"app_version\":\"{version}\"}}\n")))),
    )
}

#[cfg(test)]
pub(crate) fn maintain_chronology(db: &AppDb, git: &GitBinary, id: i64) -> bool {
    db.get_repository(id)
        .ok()
        .as_ref()
        .and_then(|r| ChronologyAttempt::for_repo(r, is_shared_repo(db, id)))
        .is_some_and(|attempt| run_chronology_attempt(db, git, attempt))
}

#[cfg(test)]
pub(in crate::sync) fn fixture_maintenance_with_fetch(
    db: &AppDb,
    git: &GitBinary,
    id: i64,
    fetch_heads: &impl Fn(&GitBinary, &Path) -> Result<(), git_sync::NetError>,
) {
    let repo = db.get_repository(id).unwrap();
    let attempt = ChronologyAttempt::for_repo(&repo, is_shared_repo(db, id)).unwrap();
    attempt_with_fetch(db, git, attempt, unix_now(), fetch_heads, &|_| {}, &|| {});
}

/// `pause` runs wherever a long history lets others work.
#[cfg(test)]
pub(in crate::sync) fn fixture_maintenance_paused(
    db: &AppDb,
    git: &GitBinary,
    id: i64,
    pause: &dyn Fn(),
) -> ChronologyStatus {
    let repo = db.get_repository(id).unwrap();
    let attempt = ChronologyAttempt::for_repo(&repo, is_shared_repo(db, id)).unwrap();
    let fetch = |git: &GitBinary, root: &Path| git_sync::fetch_shared_heads(git, root);
    REFUSED.lock().unwrap().remove(&id);
    attempt_with_fetch(db, git, attempt, unix_now(), &fetch, &|_| {}, pause);
    maintenance_status(db, id)
}

#[cfg(test)]
pub(in crate::sync) fn fixture_maintenance_trace(
    db: &AppDb,
    git: &GitBinary,
    id: i64,
) -> (Vec<Vec<String>>, usize) {
    let repo = db.get_repository(id).unwrap();
    let attempt = ChronologyAttempt::for_repo(&repo, is_shared_repo(db, id)).unwrap();
    let commands = std::cell::RefCell::new(Vec::new());
    let proofs = std::cell::Cell::new(0);
    attempt_with_fetch(
        db,
        git,
        attempt,
        unix_now(),
        &|git, root| {
            git_sync::fetch_shared_heads_observed(git, root, |args| {
                commands
                    .borrow_mut()
                    .push(args.iter().map(|arg| (*arg).to_owned()).collect());
            })
        },
        &|status| {
            if status.phase == "proof" {
                proofs.set(proofs.get() + 1);
            }
        },
        &|| {},
    );
    (commands.into_inner(), proofs.get())
}

fn attempt_with_fetch(
    db: &AppDb,
    git: &GitBinary,
    attempt: ChronologyAttempt,
    now: i64,
    fetch_heads: &impl Fn(&GitBinary, &Path) -> Result<(), git_sync::NetError>,
    observe_phase: &impl Fn(&ChronologyStatus),
    pause: &dyn Fn(),
) -> bool {
    let id = attempt.id;
    let guard = specs_policy_guard(id);
    let Ok(hold) = guard.try_lock() else {
        return false;
    };
    let Ok(repo) = db.get_repository(id) else {
        return false;
    };
    let root = &attempt.root;
    if repo.local_path.as_deref().map(Path::new) != Some(root)
        || !lifecycle_is_current(id, root, attempt.generation)
        || !is_git_repo(root)
    {
        return false;
    }
    let Ok(state) = db.get_shared_state(id) else {
        return false;
    };
    let Some(login) = db.github_login() else {
        return false;
    };
    let Some(github) = repo.github_name.as_deref() else {
        return false;
    };
    if !state.shared_mode && ss::repo_owner_is(github, &login) {
        return false;
    }
    let import = ss::read_shared_import(db, id);
    let known = is_shared_state(&state) || import.pending_join_probe.is_some();
    if !known && !probe_interval_elapsed(&import, now) {
        return false;
    }
    if public_hold::still_held(db, git, &repo, root) {
        return false;
    }
    if !net_slot(NetKind::Fetch, id, root, min_net_interval())
        || !known && !take_probe_slot(db, id, now)
    {
        return false;
    }
    let before = ss::read_shared_import(db, id).blobs;
    let previous = STATUS
        .lock()
        .unwrap()
        .get(&id)
        .and_then(|(key, _, proof)| (key == &attempt).then(|| proof.clone()).flatten());
    let put = |generation, value, proof| {
        if lifecycle_is_current(id, root, generation) {
            let key = ChronologyAttempt {
                generation,
                ..attempt.clone()
            };
            STATUS.lock().unwrap().insert(id, (key, value, proof));
        }
    };
    // Don't flicker on the routine fetch of a verified checkout. Once a
    // full proof starts, the previous observation is no longer current.
    let progress = |generation, status| {
        observe_phase(&status);
        if status.phase != "fetch" || maintenance_status(db, id).state != "verified" {
            put(generation, status, None);
        }
    };
    let mut generation = attempt.generation;
    progress(
        generation,
        ChronologyStatus {
            state: "retrying",
            phase: "fetch",
            detail: None,
        },
    );
    let scoped_git = git_sync::github::for_repo(git, db, &repo, &login);
    let step = run(
        db,
        &scoped_git,
        &repo,
        root,
        github,
        &login,
        &state,
        &mut generation,
        previous.as_ref(),
        fetch_heads,
        &progress,
    );
    let result = step.and_then(|step| match step {
        Step::Verified(known) => Ok(known),
        Step::Read(prepared) => {
            // Reading a long history takes minutes and needs commits only:
            // syncs and deliveries use the repository meanwhile (T-000361).
            drop(hold);
            prepared.read(
                db,
                &scoped_git,
                &|status| progress(generation, status),
                pause,
            );
            let _hold = guard.lock().unwrap_or_else(|p| p.into_inner());
            settle(
                db,
                &scoped_git,
                &repo,
                root,
                &login,
                generation,
                *prepared,
                fetch_heads,
            )
        }
    });
    let (status, proof) = match result {
        Ok(proof) => {
            let verified = ChronologyStatus {
                state: "verified",
                phase: "checkout",
                detail: None,
            };
            (verified, Some(proof))
        }
        Err(status) => (status, None),
    };
    record_outcome(id, &status);
    put(generation, status, proof);
    lifecycle_is_current(id, root, generation) && ss::read_shared_import(db, id).blobs != before
}

/// The proof succeeded and the remote did not take it: worth another try.
const NOT_PUBLISHED: &str = "publication failed: ";

/// Progress or a delivery problem, not a verdict on the pinned history.
fn is_passing(error: &str) -> bool {
    [
        edit_history::REPLAY_PENDING,
        NOT_PUBLISHED,
        "retry after fetch",
        "Network: ",
        "Timeout: ",
        "Auth: ",
    ]
    .iter()
    .any(|kind| error.contains(kind))
}

/// Everything a history check reads. `None` when the checkout cannot be named:
/// such a pass is never remembered.
fn refusal_input(
    git: &GitBinary,
    root: &Path,
    login: &str,
    structure: &ProjectStructure,
    share_specs: bool,
    import: &ss::SharedImport,
) -> Option<VerifiedInput> {
    Some(VerifiedInput {
        login: login.to_owned(),
        pinned: pin_enrolled(git, root, structure).ok()?,
        branch: current_branch(git, root).ok()??,
        head: git_sync::rev_parse(git, root, "HEAD").ok()??,
        share_specs,
        imported: import.blobs.clone(),
    })
}

fn checkout(e: String) -> ChronologyStatus {
    ChronologyStatus::retry("checkout", e)
}

fn network(e: String) -> ChronologyStatus {
    ChronologyStatus::retry("fetch", e)
}

fn proof(e: String) -> ChronologyStatus {
    if e.contains(edit_history::REPLAY_PENDING) {
        ChronologyStatus::retry("proof", e)
    } else {
        ChronologyStatus::blocked("proof", e)
    }
}

/// Remember a verdict on these inputs, not a hiccup on the way to it.
fn refuse(id: i64, input: Option<&VerifiedInput>, status: ChronologyStatus) -> ChronologyStatus {
    let passing = status.detail.as_deref().is_some_and(is_passing);
    if let Some(input) = input.filter(|_| !passing) {
        let refusal = (input.clone(), status.clone(), Instant::now());
        REFUSED.lock().unwrap().insert(id, refusal);
    }
    status
}

enum Step {
    /// Nothing has changed since the last successful check.
    Verified(VerifiedInput),
    Read(Box<Prepared>),
}

/// What the first half of an attempt saw: pinned commits, whose history can be
/// read while others work with the repository.
struct Prepared {
    pass: RepoPass,
    structure: ProjectStructure,
    dev: String,
    tip: String,
    marker: String,
    origin: edit_history::ActivationOrigin,
    pinned: BTreeMap<String, String>,
    scope: Vec<String>,
    minimum: &'static str,
    input: Option<VerifiedInput>,
}

impl Prepared {
    /// A checkout without local work that is only behind takes the published
    /// commits at once, as `git pull` would: letters are not delivered into a
    /// checkout that is behind, and a proof can take long or be refused. The
    /// database still waits for the proof.
    fn follow_published(&self, git: &GitBinary) -> Result<bool, ChronologyStatus> {
        let root = &self.pass.root;
        let Some(branch) = current_branch(git, root).map_err(checkout)? else {
            return Ok(false);
        };
        let Some(target) = self.pinned.get(&branch) else {
            return Ok(false);
        };
        let Some(head) = git_sync::rev_parse(git, root, "HEAD").map_err(checkout)? else {
            return Ok(false);
        };
        if &head == target
            || !git_sync::is_ancestor(git, root, &head, target).map_err(checkout)?
            || !repo_ready(git, root)
            || !tracked_files_clean(git, root).map_err(checkout)?
        {
            return Ok(false);
        }
        let follow = || -> Result<bool, String> {
            self.origin
                .check_held_tip(git, root, Some(&branch), target)?;
            if protocol_blob(git, root, target)?.as_ref() != Some(&self.marker) {
                return Ok(false);
            }
            if self.origin.compact() {
                require_compact_addresses(git, root, target)?;
            }
            // T-000260: a tip that brings superseded text back is not followed.
            if !stale_remote_paths(git, root, &head, target, Some(&head), &self.scope).is_empty() {
                return Ok(false);
            }
            install_published(git, root, &branch, &head, target, self.origin.compact())
        };
        // Whatever stands in the way is named by the full check below.
        Ok(follow().unwrap_or(false))
    }

    /// Read everything `settle` is going to ask about. The answers are
    /// remembered by commit; an interruption only costs the portion being read.
    fn read(
        &self,
        db: &AppDb,
        git: &GitBinary,
        report: &dyn Fn(ChronologyStatus),
        pause: &dyn Fn(),
    ) {
        let root = &self.pass.root;
        let whole = |portion: &dyn Fn() -> Result<(), String>| loop {
            pause();
            match portion() {
                Err(e) if e.contains(edit_history::REPLAY_PENDING) => report(proof(e)),
                _ => return,
            }
        };
        whole(&|| plan_history_repair(db, git, &self.pass).map(|_| ()));
        let Ok(Some(branch)) = current_branch(git, root) else {
            return;
        };
        let Some(target) = self.pinned.get(&branch) else {
            return;
        };
        let heads: Vec<_> = self.pinned.values().cloned().collect();
        whole(&|| {
            edit_history::verify_snapshot(
                git,
                root,
                target,
                self.scope.clone(),
                enrolled_editors(&self.structure),
                &self.origin,
                &heads,
                Some(&self.tip),
                true,
            )
        });
    }
}

fn tracked_files_clean(git: &GitBinary, root: &Path) -> Result<bool, String> {
    let args = [
        "--no-optional-locks",
        "status",
        "--porcelain",
        "--untracked-files=no",
    ];
    Ok(git_bytes(git, root, &args, &[])?.is_empty())
}

/// Move the checkout to a published commit without touching local work.
fn install_published(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    head: &str,
    target: &str,
    compact: bool,
) -> Result<bool, String> {
    let old_tree = compact && !compact_at(git, root, head)?;
    activation_retry::adopt_published(git, root, head, target, || {
        if cfg!(windows) && old_tree {
            git_sync::transport::install_current_old_tree(git, root, branch, head, target)
        } else {
            git_sync::transport::install_current(git, root, branch, head, target)
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn run(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    github: &str,
    login: &str,
    state: &RepoSharedState,
    generation: &mut u64,
    previous: Option<&VerifiedInput>,
    fetch_heads: &impl Fn(&GitBinary, &Path) -> Result<(), git_sync::NetError>,
    report: &impl Fn(u64, ChronologyStatus),
) -> Result<Step, ChronologyStatus> {
    let authority = |e| ChronologyStatus::blocked("enrollment", e);
    let owner = state.shared_mode;
    let refresh = || {
        fetch_heads(git, root).map_err(|e| e.to_string())?;
        note_fetched(repo.id, root);
        Ok(())
    };
    let fetch = || refresh().map_err(network);
    let stale = |status: ChronologyStatus| {
        if !owner {
            let _ =
                super::super::topology::unavailable(db, repo.id, "source owner ref is unavailable");
        }
        status
    };
    verify_bound_origin(git, root, github)
        .map_err(authority)
        .map_err(stale)?;
    fetch().map_err(stale)?;
    let admins = ss::AdminVerified::load(db);
    let id = repo.id;
    let mut import = ss::read_shared_import(db, id);
    let branch_tip = |branch: &str| {
        git_sync::rev_parse(git, root, &remote_ref(branch))
            .map_err(network)?
            .ok_or_else(|| network(format!("origin/{branch}: no fetched tip")))
    };

    let dev = if owner {
        if !ss::can_enable_shared(github, login, &admins) {
            return Err(authority(
                "the installation is not the verified owner".into(),
            ));
        }
        own_branch_of(db, id).ok_or_else(|| authority("no eligible owner branch".into()))?
    } else {
        if import.disabling.is_some() {
            return Err(authority("shared mode is being disabled".into()));
        }
        match ss::discover_structure(
            git,
            root,
            github,
            import.pinned_dev_branch.as_deref(),
            &admins,
        )
        .map_err(authority)
        .map_err(stale)?
        {
            DiscoverOutcome::Found(s, _) => s.main.dev_branch,
            DiscoverOutcome::NotFound => {
                cancel_enrollment(db, id).map_err(authority)?;
                return Err(stale(authority(format!(
                    "no committed {STRUCTURE_REL_PATH} on the owner ref"
                ))));
            }
            DiscoverOutcome::Untrusted(e) => return Err(stale(authority(e))),
        }
    };
    let mut tip = branch_tip(&dev).map_err(stale)?;
    if owner
        && git_sync::blob_sha_at(git, root, &tip, STRUCTURE_REL_PATH)
            .map_err(authority)?
            .is_none()
    {
        if protocol_blob(git, root, &tip).map_err(proof)?.is_some()
            || import
                .published_owner_branch
                .as_deref()
                .is_some_and(|b| same_branch(b, &dev))
        {
            return Err(authority(format!(
                "origin/{dev}: missing committed {STRUCTURE_REL_PATH}"
            )));
        }
        // Only an explicit owner shared-mode setup can bootstrap. Never
        // promote a checkout-only structure (and its unproved writer roster).
        let built = ss::build_structure(db, id, login, None).map_err(authority)?;
        if built.project.project_type == crate::models::CENTER
            && !center_writers_ready(git, root, &built)
        {
            return Err(authority(
                "Shared Centers require Solo Dev Hub 1.26.0 or later".into(),
            ));
        }
        let built = super::super::topology::enrollment_only(built, None, github);
        let body = ss::serialize_structure(&built);
        let template = db
            .get_template_file("_global", ".gitattributes.tmpl")
            .map_err(|e| authority(e.to_string()))?
            .map(|t| t.content)
            .unwrap_or_else(|| SHARED_ATTRIBUTE_LINES.join("\n"));
        let attrs = git_sync::show_file(git, root, &tip, ".gitattributes").map_err(authority)?;
        let rendered = super::super::managed_block::render_managed_block(
            &gitattributes_template_for(&template, true),
            attrs
                .as_deref()
                .map(std::str::from_utf8)
                .transpose()
                .map_err(|e| authority(e.to_string()))?
                .unwrap_or_default(),
        );
        publish(
            git,
            root,
            login,
            &dev,
            &tip,
            &[
                bytes(STRUCTURE_REL_PATH, body),
                bytes(".gitattributes", rendered),
            ],
        )
        .map_err(network)?;
        fetch()?;
        tip = branch_tip(&dev)?;
    }
    let mut structure = trusted_owner_structure(db, git, repo, root, &tip)
        .map_err(authority)
        .map_err(stale)?;
    let role = ss::derive_role(Some(&structure), Some(login))
        .ok_or_else(|| authority("the installation has no shared role".into()))?;
    if !same_branch(&structure.main.dev_branch, &dev) || owner != (role == Role::Main) {
        return Err(stale(authority(format!(
            "origin/{dev}: owner authority does not match this binding"
        ))));
    }
    let mut topology_verified = false;
    if owner {
        // Independent of chronology or writer-version readiness. Topology
        // does not enrol a writer, nor does a failure downgrade chronology.
        let mut attempted = false;
        match super::super::topology::maintain_owner(
            db,
            git,
            repo,
            root,
            login,
            &dev,
            &tip,
            |plan| {
                attempted = true;
                verify_bound_origin(git, root, github)?;
                publish(git, root, login, &dev, &tip, plan)
            },
        ) {
            Ok(false) => {}
            Err(_) if !attempted => {}
            Ok(true) | Err(_) => {
                // An unknown push result can have reached origin. Never
                // continue from a stale pin after an attempted publication.
                fetch()?;
                tip = branch_tip(&dev)?;
                structure =
                    trusted_owner_structure(db, git, repo, root, &tip).map_err(authority)?;
                if structure.main.dev_branch != dev
                    || ss::derive_role(Some(&structure), Some(login)) != Some(role)
                {
                    return Err(authority(
                        "owner authority changed during topology refresh".into(),
                    ));
                }
            }
        }
    } else if structure.topology.is_some() && role == Role::Contributor
        || super::super::topology::has_source(db, id).unwrap_or(false)
    {
        if let Ok(assigned) =
            super::super::topology::observe(db, git, repo, root, &dev, &tip, login)
        {
            topology_verified = true;
            if assigned {
                bump_lifecycle_generation(id, root);
                *generation += 1;
            }
        }
    }
    if owner
        && !import.chronology_approvals.is_empty()
        && finish_approval(db, git, repo, root, login, &structure, &tip, &mut import).map_err(
            |e| {
                if e.starts_with("Network: ") || e.starts_with("Timeout: ") {
                    ChronologyStatus::retry("enrollment", e)
                } else {
                    ChronologyStatus::blocked("enrollment", e)
                }
            },
        )?
    {
        return Err(ChronologyStatus::retry(
            "enrollment",
            "checking the published approval",
        ));
    }
    if !owner
        && (import.pinned_dev_branch.is_none()
            || db
                .get_shared_state(id)
                .ok()
                .and_then(|state| state.shared_role)
                .as_deref()
                != Some(role.as_str()))
    {
        ss::apply_structure_locally(db, id, &structure).map_err(authority)?;
        if import.pinned_dev_branch.is_none() {
            ss::pin_after_accept(db, id, &structure).map_err(authority)?;
        }
        db.set_shared_role(id, Some(role.as_str()))
            .map_err(|e| authority(e.to_string()))?;
        bump_lifecycle_generation(id, root);
        // This worker performed that transition under the same guard. No
        // other generation may be borrowed at settlement.
        *generation += 1;
        if !is_shared_state(state) && import.pending_join_probe.is_none() {
            // Hand newly discovered repos to the independent shared worker;
            // the serial probe lane never becomes a history scan.
            return Err(ChronologyStatus::retry(
                "enrollment",
                "trusted structure found; checking the enrolled refs next",
            ));
        }
    } else if owner && import.published_owner_branch.as_deref() != Some(&dev) {
        import.published_owner_branch = Some(dev.clone());
        ss::write_shared_import(db, id, &import).map_err(authority)?;
    }
    if role == Role::Contributor
        && members::follow_assigned_branch(db, id, &structure, login).map_err(authority)?
    {
        bump_lifecycle_generation(id, root);
        *generation += 1;
    }
    let waiting = [SharedStatus::PendingApproval, SharedStatus::Removed];
    if role == Role::Contributor
        && waiting
            .iter()
            .any(|status| state.shared_status.as_deref() == Some(status.as_str()))
    {
        db.set_shared_status(id, None)
            .map_err(|e| authority(e.to_string()))?;
    }
    let current = db
        .get_repository(id)
        .map_err(|e| authority(e.to_string()))?;
    let mut pass = new_pass(&current, root, login);
    pass.role = Some(role);
    pass.structure = Some(structure.clone());
    pass.own_branch = own_branch_of(db, id);
    pass.fetched = true;
    if role == Role::Pending {
        if (import.pending_join.is_some() || import.pending_join_probe.is_some())
            && send_pending_join(db, git, &pass, false).map_err(network)?
        {
            db.set_shared_status(id, Some(SharedStatus::PendingApproval.as_str()))
                .map_err(|e| authority(e.to_string()))?;
        }
        if removed(git, &pass) {
            db.set_shared_status(id, Some(SharedStatus::Removed.as_str()))
                .map_err(|e| authority(e.to_string()))?;
        }
        return Err(ChronologyStatus::retry("enrollment", "awaiting enrollment"));
    }
    if import.pending_join.is_some() || import.pending_join_probe.is_some() {
        cancel_pending_join(db, id).map_err(authority)?;
    }
    if let Some(intent) = &import.first_project_sync {
        if role != Role::Contributor || !matches_first_sync(&pass, intent) {
            cancel_enrollment(db, id).map_err(authority)?;
        } else if let Some(project) = current.project_id {
            // Rebuild the in-memory continuation after restart. The worker
            // consumes it only after the proof for this generation succeeds.
            if structure.topology.is_none()
                && !super::super::topology::has_source(db, id).map_err(authority)?
                || topology_verified
                    && db
                        .verified_contributor_assignment(id, project)
                        .map_err(|e| authority(e.to_string()))?
            {
                pass.lifecycle_gen = Some(*generation);
                defer_project(&pass, project);
            } else {
                forget_project(id, project);
            }
        }
    }
    pass.share_specs = effective_share_specs(db, repo, Some(&structure)).map_err(authority)?;
    let input = refusal_input(git, root, login, &structure, pass.share_specs, &import);
    if let Some(input) = &input {
        let refused = REFUSED.lock().unwrap();
        if let Some((_, status, _)) = refused
            .get(&id)
            .filter(|(key, _, at)| key == input && at.elapsed() < REFUSAL_TTL)
        {
            return Err(status.clone());
        }
    }
    let refuse = |status| refuse(id, input.as_ref(), status);
    if let Some(previous) = previous.filter(|p| {
        p.login == login
            && p.share_specs == pass.share_specs
            && p.imported == import.blobs
            && import.chronology_approvals.is_empty()
    }) {
        // Recheck fetched refs and cheap mutable checkout predicates. An
        // unchanged verified snapshot is not permission to write anything.
        if pin_enrolled(git, root, &structure).is_ok_and(|pins| pins == previous.pinned)
            && current_branch(git, root).is_ok_and(|b| b.as_ref() == Some(&previous.branch))
            && repo_ready(git, root)
            && git_sync::is_shallow(git, root).is_ok_and(|shallow| !shallow)
            && verify_clean_import_inputs(git, root, &previous.head, &[]).is_ok()
        {
            return Ok(Step::Verified(previous.clone()));
        }
    }
    // Version publication touches only this writer's authoritative ref, not
    // the legacy mirror of this declaration on another writer's branch.
    publish_version_during_activation_hold(db, git, &mut pass).map_err(network)?;
    if pass.committed {
        fetch()?;
        tip = branch_tip(&dev)?;
        if trusted_owner_structure(db, git, repo, root, &tip).map_err(authority)? != structure {
            return Err(network(
                "owner structure moved during version publication".into(),
            ));
        }
    }
    report(
        *generation,
        ChronologyStatus {
            state: "retrying",
            phase: "proof",
            detail: None,
        },
    );
    if !ensure_reachable_history(git, root, &structure).map_err(proof)? {
        return Err(ChronologyStatus::retry(
            "proof",
            "retrieving enrolled shallow history",
        ));
    }
    if branch_tip(&dev)? != tip {
        return Err(network(
            "canonical ref moved during history retrieval".into(),
        ));
    }
    let pinned = pin_enrolled(git, root, &structure).map_err(network)?;
    if pinned.get(&dev) != Some(&tip) {
        return Err(network(
            "canonical ref moved before chronology proof".into(),
        ));
    }
    let marker = protocol_blob(git, root, &tip).map_err(proof)?;
    let minimum = marker
        .as_ref()
        .map_or(Ok(HISTORY_REPAIR_MIN_VERSION), |marker| {
            minimum_for_marker(git, root, marker)
        })
        .map_err(proof)?;
    check_writers(git, root, &structure, &pinned, minimum)
        .map_err(|e| ChronologyStatus::retry("writers", e))?;
    if marker.is_none() {
        require_everyone(&structure, &pinned).map_err(network)?;
        if !owner {
            return Err(ChronologyStatus::retry(
                "proof",
                format!("origin/{dev}: awaiting owner chronology"),
            ));
        }
        // Check exact residue before replay or publication. Unrelated dirty
        // files are not proof or input. The existing residue verifier is also
        // responsible for saving those exact bytes during local adoption.
        let residue = interrupted_activation(db, git, &pass)
            .map_err(|e| proof(format!("{PROTOCOL_PATH}: {e}")))?;
        if residue.is_none() {
            require_committed_worktree_marker(git, root).map_err(proof)?;
        }
        // An absent endpoint marker is not necessarily a first activation.
        // A removed published epoch needs recovery, never a fresh baseline.
        let history = git_bytes(
            git,
            root,
            &["log", "-1", "--format=%H", "--full-history", &tip],
            &[PROTOCOL_PATH.into()],
        )
        .map_err(proof)?;
        if !history.is_empty() {
            return Err(proof(format!(
                "origin/{dev}:{PROTOCOL_PATH}: previously published marker is missing"
            )));
        }
        let published = publish_initial(db, git, &pass, &structure, &pinned, &tip)
            .map_err(proof)
            .map_err(&refuse)?;
        if let Some(residue) = residue {
            if !residue
                .with_room(git, || {
                    git_sync::transport::install_activation_at(
                        git,
                        root,
                        &residue.checkout,
                        &dev,
                        &tip,
                        &published,
                    )
                })
                .map_err(checkout)?
            {
                return Err(checkout(
                    "activation is published; checkout still needs adoption".into(),
                ));
            }
        }
        return Err(ChronologyStatus::retry(
            "checkout",
            "published; verifying delivered refs",
        ));
    }
    let (marker, origin) = match committed_origin(git, root, &tip, &structure) {
        Ok(proved) => proved,
        Err(e)
            if owner
                && minimum != COMPACT_MIN_VERSION
                && (e.contains("no proven owner activation")
                    || e.contains("no proven owner transition")) =>
        {
            require_everyone(&structure, &pinned).map_err(network)?;
            check_writers(git, root, &structure, &pinned, RESTART_MIN_VERSION)
                .map_err(|reason| ChronologyStatus::retry("writers", format!("{e}; {reason}")))?;
            let old = marker.as_deref().expect("published old marker");
            match publish_compact(
                db, git, &pass, &structure, &pinned, &tip, old, None, &refresh,
            )
            .map_err(proof)?
            {
                CompactPublication::Deferred(reason) => {
                    return Err(refuse(proof(format!("{e}; {reason}"))))
                }
                CompactPublication::Published => {}
            }
            return Err(ChronologyStatus::retry(
                "checkout",
                "replacement chronology published; verifying checkout",
            ));
        }
        Err(e) => return Err(proof(format!("origin/{dev}:{PROTOCOL_PATH}: {e}"))),
    };
    let mut scope = plumb_pathspec(Role::Contributor, login, pass.share_specs);
    scope.extend(IMPORT_FILES.iter().map(|p| (*p).into()));
    scope.sort();
    scope.dedup();
    if owner {
        pass.recipients = pinned.keys().cloned().collect();
    }
    let mut prepared = Prepared {
        pass,
        structure,
        dev,
        tip,
        marker,
        origin,
        pinned,
        scope,
        minimum,
        input,
    };
    if prepared.follow_published(git)? {
        // The refusal remembered for this commit has to name the new one.
        prepared.input = refusal_input(
            git,
            root,
            login,
            &prepared.structure,
            prepared.pass.share_specs,
            &import,
        );
    }
    Ok(Step::Read(Box::new(prepared)))
}

/// The second half, once the histories are read: publish, adopt, import. The
/// lock was free in between, so nothing seen before it is taken for granted.
fn settle(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    login: &str,
    generation: u64,
    prepared: Prepared,
    fetch_heads: &impl Fn(&GitBinary, &Path) -> Result<(), git_sync::NetError>,
) -> Result<VerifiedInput, ChronologyStatus> {
    let id = repo.id;
    let refresh = || fetch_heads(git, root).map_err(|e| e.to_string());
    let Prepared {
        mut pass,
        structure,
        dev,
        tip,
        marker,
        origin,
        pinned,
        scope,
        minimum,
        input,
    } = prepared;
    let current = db.get_repository(id).map_err(|e| checkout(e.to_string()))?;
    if current.local_path != repo.local_path
        || current.github_name != repo.github_name
        || !lifecycle_is_current(id, root, generation)
        || db.github_login().as_deref() != Some(login)
        || effective_share_specs(db, repo, Some(&structure)).ok() != Some(pass.share_specs)
    {
        return Err(checkout(
            "the repository changed while its history was read".into(),
        ));
    }
    verify_repo_origin(git, root, &current).map_err(checkout)?;
    if pin_enrolled(git, root, &structure).map_err(network)? != pinned {
        return Err(network(
            "enrolled refs moved while their history was read".into(),
        ));
    }
    let refuse = |status| refuse(id, input.as_ref(), status);
    let owner = pass.role == Some(Role::Main);
    let mut independent_hold = None;
    let mut compact_hold = None;
    if owner {
        match repair_published_history(db, git, &mut pass) {
            Ok(true) => {
                return Err(ChronologyStatus::retry(
                    "checkout",
                    "published repair; verifying delivered refs",
                ));
            }
            Ok(false) => {}
            // Nothing below can be proved before the whole history is read.
            Err(e) if e.contains(edit_history::REPLAY_PENDING) => return Err(proof(e)),
            Err(e) => independent_hold = Some(e),
        }
        if independent_hold.is_none()
            && !origin.compact()
            && minimum == HISTORY_REPAIR_MIN_VERSION
            && require_everyone(&structure, &pinned).is_ok()
            && check_writers(git, root, &structure, &pinned, COMPACT_MIN_VERSION).is_ok()
        {
            match publish_compact(
                db,
                git,
                &pass,
                &structure,
                &pinned,
                &tip,
                &marker,
                Some(&origin),
                &refresh,
            )
            .map_err(|e| ChronologyStatus::retry("proof", e))?
            {
                CompactPublication::Published => {
                    return Err(ChronologyStatus::retry(
                        "checkout",
                        "compact chronology published; verifying checkout",
                    ));
                }
                CompactPublication::Deferred(reason) => compact_hold = Some(reason),
            }
        }
    }
    let require_current_v2_pins = |pinned: &BTreeMap<String, String>| {
        if compact_hold.is_some()
            && pin_enrolled(git, root, &structure).map_err(network)? != *pinned
        {
            return Err(network(
                "enrolled refs moved during v2 adoption or import".into(),
            ));
        }
        Ok(())
    };
    let adopt_and_import = || {
        let branch = current_branch(git, root)
            .map_err(checkout)?
            .filter(|b| pinned.contains_key(b))
            .ok_or_else(|| checkout("checkout is not on an enrolled branch".into()))?;
        let target = &pinned[&branch];
        origin
            .check_held_tip(git, root, Some(&branch), target)
            .map_err(proof)?;
        if origin.compact() {
            for revision in pinned.values() {
                require_compact_addresses(git, root, revision).map_err(proof)?;
            }
        }
        let verify = |rev, paths| {
            verify_recovered_input(git, root, rev, &marker, paths, &structure, &origin)
        };
        if let Err(e) = verify(target, scope) {
            independent_hold = Some(independent_hold.unwrap_or(e));
        }
        let head = git_sync::rev_parse(git, root, "HEAD")
            .map_err(checkout)?
            .ok_or_else(|| checkout("checkout has no HEAD".into()))?;
        if !repo_ready(git, root) {
            return Err(checkout(format!(
                "{branch}: checkout has an operation in progress"
            )));
        }
        let forward =
            &head == target || git_sync::is_ancestor(git, root, &head, target).map_err(checkout)?;
        let published_parent = if !forward && origin.compact() {
            published_transport_parent(git, root, &head, std::slice::from_ref(target))
                .map_err(proof)?
        } else {
            None
        };
        let checkout_tip = if &head == target || published_parent.as_ref() == Some(target) {
            head
        } else {
            if let Some(reason) = independent_hold {
                // Do not adopt a partially proved target just to import a
                // different path. The existing checkout may still be usable.
                return Err(proof(reason));
            }
            let mut spent = None;
            let install = if forward {
                target.clone()
            } else if let Some(join) =
                join_spent_history(git, root, &branch, &head, target, login, &|path| {
                    overtaken_receipt(db, repo.id, path)
                })
                .map_err(checkout)?
            {
                spent = Some(join.clone());
                join
            } else if published_parent.is_some()
                && tracked_files_clean(git, root).map_err(checkout)?
            {
                // This join contains no tree changes of its own: its
                // exact second-parent tree was published and is an ancestor
                // of today's proved target. Preserve its local first-parent
                // history while adopting the new publication's tree.
                let message = format!("{TRANSPORT_MERGE_SUBJECT}\n\nSDH-Participant: {login}");
                let join = git_sync::transport::join_published_tree(
                    git,
                    root,
                    &head,
                    target,
                    &message,
                    SDH_COMMIT_NAME,
                    SDH_COMMIT_EMAIL,
                )
                .map_err(checkout)?;
                if pin_enrolled(git, root, &structure).map_err(network)? != pinned {
                    return Err(network(
                        "enrolled refs moved during chronology adoption".into(),
                    ));
                }
                join
            } else {
                return Err(checkout(format!(
                    "{branch}: checkout cannot fast-forward without disturbing local work"
                )));
            };
            require_current_v2_pins(&pinned)?;
            let installed =
                install_published(git, root, &branch, &head, &install, origin.compact())
                    .map_err(checkout)?;
            if !installed {
                return Err(checkout(format!(
                    "{branch}: checkout cannot fast-forward without disturbing local work"
                )));
            }
            if spent.is_some() {
                // The join has the published tree, so neither the index nor a
                // file changes here. A commit made meanwhile keeps the join.
                let moved = git_sync::update_ref_cas(
                    git,
                    root,
                    &local_ref(&branch),
                    target,
                    spent.as_deref(),
                )
                .map_err(checkout)?;
                if !moved {
                    return Err(checkout(format!("{branch}: checkout changed; retrying")));
                }
                target.clone()
            } else {
                install
            }
        };
        let binding = format!("{} {dev}", structure.main.login);
        // Pending local document edits do not substitute for the Git snapshot.
        // A changed protocol marker is different: don't display a verified
        // checkout while its dispatch metadata disagrees with the committed one.
        verify_clean_import_inputs(git, root, &checkout_tip, &[]).map_err(proof)?;
        if git_sync::config_get(git, root, DRIVER_AUTHORITY_KEY)
            .map_err(checkout)?
            .as_deref()
            != Some(&binding)
        {
            git_sync::config_set(git, root, DRIVER_AUTHORITY_KEY, &binding).map_err(checkout)?;
        }
        register_merge_driver(git, root).map_err(checkout)?;
        require_current_v2_pins(&pinned)?;
        if let Err(e) = import_incoming_verified(db, git, id, root, Some(&checkout_tip)) {
            // What the import misses may be the very repair that is not
            // published yet: name that instead of "run SDH sync".
            return Err(proof(independent_hold.unwrap_or(e)));
        }
        if let Some(reason) = independent_hold {
            return Err(refuse(proof(reason)));
        }
        if pin_enrolled(git, root, &structure).map_err(network)? != pinned {
            return Err(network("enrolled refs moved during verification".into()));
        }
        Ok(VerifiedInput {
            login: login.to_owned(),
            branch,
            head: checkout_tip,
            pinned,
            share_specs: pass.share_specs,
            imported: ss::read_shared_import(db, id).blobs,
        })
    };
    let result = adopt_and_import();
    if let Some(reason) = compact_hold {
        // Keep the actual prerequisite visible, and do not cache this as a
        // settled verification: the next worker pass must retry migration.
        let mut status = result
            .err()
            .unwrap_or_else(|| ChronologyStatus::retry("proof", "v2 checkout and import verified"));
        status.detail = Some(match status.detail {
            Some(detail) => format!("{reason}; {detail}"),
            None => reason,
        });
        return Err(refuse(status));
    }
    result
}

/// Old deliveries of this install can leave the checked out branch beside the
/// published one for good: an ordinary pull would put the published chronology
/// on a side line, and nobody but the app made those commits. When all of them
/// are its own and joining them adds nothing to the published tree, the
/// checkout can simply continue from there (T-000348). Returns a commit with
/// the published tree above both histories; the replaced tip keeps a ref.
///
/// A rule decision the publisher gave up on (`given_up` returns its bytes) adds
/// nothing either: it used to keep such a branch ahead forever (T-000354).
/// Neither does a journal that records the same edit under another marker
/// (T-000356).
fn join_spent_history(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    head: &str,
    published: &str,
    login: &str,
    given_up: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, String> {
    let authors = git_sync::run_ok(
        git,
        root,
        &[
            "--no-replace-objects",
            "log",
            "--no-merges",
            "--format=%an <%ae>",
            &format!("{published}..{head}"),
        ],
    )?;
    let ours = format!("{SDH_COMMIT_NAME} <{SDH_COMMIT_EMAIL}>");
    if String::from_utf8_lossy(&authors.stdout)
        .lines()
        .any(|author| author != ours)
    {
        return Ok(None);
    }
    let message = format!("{TRANSPORT_MERGE_SUBJECT}\n\nSDH-Participant: {login}");
    let merged = git_sync::transport::merge_candidate(
        git,
        root,
        branch,
        head,
        published,
        &message,
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
        &[],
        &BTreeSet::new(),
    );
    let Ok(git_sync::transport::Candidate::Merged(join)) = merged else {
        return Ok(None);
    };
    let left = git_sync::run_ok(
        git,
        root,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-status",
            published,
            &join,
        ],
    )?;
    let left = split_nul(&left.stdout);
    for change in left.chunks(2) {
        let [status, path] = change else {
            return Err("invalid Git diff entry".into());
        };
        if status == "M" && same_edit(git, root, published, &join, path)? {
            continue;
        }
        let Some(receipt) = given_up(path).filter(|_| status == "A") else {
            return Ok(None);
        };
        if git_sync::show_file(git, root, &join, path)?.as_deref() != Some(receipt.as_bytes()) {
            return Ok(None);
        }
    }
    let join = if left.is_empty() {
        join
    } else {
        git_sync::transport::join_published_tree(
            git,
            root,
            head,
            published,
            &message,
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )?
    };
    let kept = format!("refs/sdh/replaced/{branch}/{head}");
    if git_sync::rev_parse(git, root, &kept)?.is_none() {
        git_sync::update_ref_cas(git, root, &kept, head, None)?;
    }
    Ok(Some(join))
}

/// Two journals of one edit: the same values at the same time, only the random
/// marker of the installation that wrote them differs.
fn same_edit(
    git: &GitBinary,
    root: &Path,
    left: &str,
    right: &str,
    path: &str,
) -> Result<bool, String> {
    if !edit_clocks::is_compact_address(path) {
        return Ok(false);
    }
    let unmarked = |rev: &str| -> Result<_, String> {
        let Some(text) = git_sync::show_file(git, root, rev, path)? else {
            return Ok(None);
        };
        let Ok(mut ledger) = edit_clocks::ClockLedger::parse_at(&text, path) else {
            return Ok(None);
        };
        for entry in ledger.entries.values_mut() {
            entry.src.clear();
        }
        Ok(Some((ledger.file, ledger.entries)))
    };
    let left = unmarked(left)?;
    Ok(left.is_some() && left == unmarked(right)?)
}

/// A decision on a rule text that has been replaced since: never published, and
/// the database keeps it.
fn overtaken_receipt(db: &AppDb, repo_id: i64, path: &str) -> Option<String> {
    use crate::sync::rule_proposals::{decision_file_name, RULE_DECISIONS_REL_DIR};
    let name = path
        .strip_prefix(RULE_DECISIONS_REL_DIR)?
        .strip_prefix('/')?;
    db.list_rule_acceptances(repo_id)
        .ok()?
        .into_iter()
        .find(|a| {
            a.pub_state == crate::models::acceptance_pub_state::OVERTAKEN
                && decision_file_name(&a.rule, &a.proposer_login, &a.decided_rev) == name
        })
        .map(|a| a.receipt_json)
}

#[cfg(test)]
mod scheduling_tests {
    use super::*;
    use crate::sync::shared::test_support::{g, gb};
    use std::cell::Cell;

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn only_own_deliveries_that_add_nothing_are_spent() {
        use crate::sync::shared::test_support::{configure, write};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        g(root, &["init", "-qb", "dev"]);
        configure(root);
        let commit = |author: &str, name: &str, text: &str| {
            write(root, name, text);
            g(root, &["add", "."]);
            let author = format!("--author={author}");
            g(root, &["commit", "-qm", "commit", "--allow-empty", &author]);
            g(root, &["rev-parse", "HEAD"])
        };
        let ours = format!("{SDH_COMMIT_NAME} <{SDH_COMMIT_EMAIL}>");
        let base = commit("Dev <dev@example.invalid>", "docs/a.md", "one\n");
        commit(&ours, "docs/a.md", "two\n");
        let published = commit("Dev <dev@example.invalid>", "code.txt", "new\n");
        let spent = |head: &str| {
            let given_up = |path: &str| (path == "docs/old.json").then(|| "old".to_string());
            join_spent_history(&gb(), root, "dev", head, &published, "owner", &given_up).unwrap()
        };
        let local = |author: &str, text: &str| {
            g(root, &["reset", "-q", "--hard", &base]);
            commit(author, "docs/a.md", text)
        };

        let head = local("Dev <dev@example.invalid>", "two\n");
        assert!(spent(&head).is_none(), "somebody's own commit stays");
        let head = local(&ours, "three\n");
        assert!(spent(&head).is_none(), "it conflicts");
        let head = local(&ours, "two\n");
        let more = commit(&ours, "docs/b.md", "extra\n");
        assert!(spent(&more).is_none(), "it still has something to deliver");
        g(root, &["reset", "-q", "--hard", &head]);
        let other = commit(&ours, "docs/old.json", "another");
        assert!(spent(&other).is_none(), "not the bytes given up on");
        g(root, &["reset", "-q", "--hard", &head]);
        let old = commit(&ours, "docs/old.json", "old");
        let join = spent(&old).unwrap();
        assert_eq!(
            g(root, &["rev-parse", &format!("{join}^{{tree}}")]),
            g(root, &["rev-parse", &format!("{published}^{{tree}}")])
        );

        g(root, &["reset", "-q", "--hard", &head]);
        let join = spent(&head).unwrap();
        let tree = |rev: &str| g(root, &["rev-parse", &format!("{rev}^{{tree}}")]);
        assert_eq!(tree(&join), tree(&published));
        let kept = format!("refs/sdh/replaced/dev/{head}");
        assert_eq!(g(root, &["rev-parse", &kept]), head);
        assert_eq!(g(root, &["rev-parse", "HEAD"]), head, "nothing moved yet");
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn a_journal_of_the_same_edit_adds_nothing() {
        use crate::sync::shared::test_support::{configure, write};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        g(root, &["init", "-qb", "dev"]);
        configure(root);
        const RULE: &str = "docs/sdh_skills/rule.md";
        let journal = edit_clocks::compact_ledger_path(RULE).unwrap();
        let author = format!("--author={SDH_COMMIT_NAME} <{SDH_COMMIT_EMAIL}>");
        let commit = |t: i64, src: &str| {
            let mut ledger = edit_clocks::ClockLedger::new(RULE);
            ledger.format = edit_clocks::COMPACT_FORMAT_VERSION;
            ledger.stamp(
                edit_clocks::FILE_KEY,
                edit_clocks::ClockEntry {
                    h: crate::sync::rule_proposals::sha256_hex(b"text\n"),
                    t,
                    src: src.into(),
                    del: false,
                },
            );
            write(root, RULE, "text\n");
            write(root, &journal, &ledger.serialize().unwrap());
            g(root, &["add", "."]);
            g(root, &["commit", "-qm", "commit", &author]);
            g(root, &["rev-parse", "HEAD"])
        };
        let base = commit(200, "w2:2222222222222222");
        write(root, "code.txt", "new\n");
        g(root, &["add", "."]);
        g(root, &["commit", "-qm", "work"]);
        let published = g(root, &["rev-parse", "HEAD"]);
        let spent = |t: i64| {
            g(root, &["reset", "-q", "--hard", &base]);
            let head = commit(t, "w2:eeeeeeeeeeeeeeee");
            join_spent_history(&gb(), root, "dev", &head, &published, "owner", &|_| None).unwrap()
        };
        let tree = |rev: &str| g(root, &["rev-parse", &format!("{rev}^{{tree}}")]);
        assert_eq!(tree(&spent(200).unwrap()), tree(&published));
        assert!(
            spent(300).is_none(),
            "a later edit still has to be delivered"
        );
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn compact_attributes_must_name_the_exact_driver_for_every_path() {
        use crate::sync::shared::test_support::{configure, write};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        g(root, &["init", "-q"]);
        configure(root);
        write(root, ".sdh/edit-clocks/v3/spaced name.json", "{}\n");
        let commit = |attributes: &str| {
            write(root, ".gitattributes", attributes);
            g(root, &["add", "."]);
            g(root, &["commit", "-qm", "attributes"]);
            g(root, &["rev-parse", "HEAD"])
        };
        let good = SHARED_ATTRIBUTE_LINES.join("\n");
        let verified = commit(&good);
        let wrong_ledger = commit(&format!(
            "{good}\n\".sdh/edit-clocks/v3/spaced name.json\" merge=sdh\n"
        ));
        let missing = commit(&good.replace("docs/done.md merge=sdh", ""));
        verify_compact_attributes(&gb(), root, &verified).unwrap();
        for rev in [wrong_ledger, missing] {
            verify_compact_attributes(&gb(), root, &rev).unwrap_err();
        }
    }

    #[test]
    fn chronology_probe_respects_interval_and_rejects_rebound_ticket() {
        let db = AppDb::new(":memory:".into()).unwrap();
        db.set_setting("github_login", "helper").unwrap();
        db.set_setting("auto_sync_enabled", "false").unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let replacement = tempfile::tempdir().unwrap();
        for root in [checkout.path(), replacement.path()] {
            g(root, &["init", "-q"]);
        }
        let repo = db
            .upsert_repository("owner/foreign", None, None, None, None, None)
            .unwrap();
        let id = db.bump_repo_id(repo.id);
        let bind = |root: &Path| rebind_local_path(&db, id, root.to_str()).unwrap();
        bind(checkout.path());
        let git = gb();
        let fetches = Cell::new(0);
        let fetch = |_: &GitBinary, _: &Path| {
            fetches.set(fetches.get() + 1);
            Err(git_sync::NetError {
                kind: git_sync::NetErrorKind::Other,
                message: "fixture offline".into(),
            })
        };
        let now = 123_456;
        let next_probe = now + PROBE_INTERVAL.as_secs() as i64;
        let initial = maintenance_candidates_at(&db, now).pop().unwrap();
        attempt_with_fetch(&db, &git, initial.clone(), now, &fetch, &|_| {}, &|| {});
        assert_eq!(fetches.get(), 1);
        attempt_with_fetch(&db, &git, initial, now + 30, &fetch, &|_| {}, &|| {});
        assert_eq!(
            fetches.get(),
            1,
            "a queued duplicate does not take a second fetch"
        );
        assert!(maintenance_candidates_at(&db, next_probe - 1).is_empty());
        let next = maintenance_candidates_at(&db, next_probe).pop().unwrap();
        bind(replacement.path());
        bind(checkout.path()); // ABA: path alone cannot identify the attempt
        attempt_with_fetch(&db, &git, next, next_probe, &fetch, &|_| {}, &|| {});
        assert_eq!(fetches.get(), 1);
        assert_eq!(maintenance_status(&db, id).detail, None);
        let current = maintenance_candidates_at(&db, now + 31).pop().unwrap();
        attempt_with_fetch(&db, &git, current, now + 31, &fetch, &|_| {}, &|| {});
        assert_eq!(fetches.get(), 2, "a new checkout gets its own probe slot");
        let due = now + 31 + PROBE_INTERVAL.as_secs() as i64;
        let retry = maintenance_candidates_at(&db, due).pop().unwrap();
        attempt_with_fetch(&db, &git, retry, due, &fetch, &|_| {}, &|| {});
        assert_eq!(fetches.get(), 3, "undiscovered repos keep probing");
    }
}

pub(super) fn bytes(path: &str, content: String) -> FileChange {
    FileChange {
        rel_path: path.into(),
        content: Some(FileContent::Bytes(content.into_bytes())),
    }
}

pub(super) fn publish(
    git: &GitBinary,
    root: &Path,
    login: &str,
    branch: &str,
    tip: &str,
    changes: &[FileChange],
) -> Result<(), String> {
    let (subject, body) = commit_message(login);
    if let Some(next) = git_sync::commit_files_onto_rev(
        git,
        root,
        tip,
        changes,
        &format!("{subject}\n\n{body}"),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )? {
        let result = git_sync::push_refs_checked(git, root, REMOTE, &[(&next, branch, Some(tip))])
            .map_err(|e| e.to_string())?;
        check_push_results(1, &result)?;
    }
    Ok(())
}

/// Record approval of the exact request already shown from the last fetched
/// owner ref. Maintenance fetches again before it can publish that decision.
pub(in crate::sync) fn queue_approval(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo: &Repository,
    root: &Path,
    me: &str,
    login: &str,
    expected_branch: Option<&str>,
) -> Result<ApproveJoinResult, String> {
    let git = git.ok_or("Git is unavailable to verify the join request")?;
    let scoped_git = git_sync::github::for_repo(git, db, repo, me);
    let git = &scoped_git;
    verify_repo_origin(git, root, repo)?;
    let dev = own_branch_of(db, repo.id).ok_or("no eligible owner branch")?;
    let tip = git_sync::rev_parse(git, root, &remote_ref(&dev))?.ok_or("no fetched owner ref")?;
    let s = fetched_activation_owner(db, git, repo, root, &tip)?;
    if s.main.dev_branch != dev || !ss::logins_equal(&s.main.login, me) {
        return Err("owner branch or identity changed during approval".into());
    }
    let request = read_join_request(git, root, &tip, login)?
        .ok_or("the join request is not on the fetched owner branch")?;
    if expected_branch.is_some_and(|branch| branch != request.branch) {
        return Err("the join request changed; review the latest branch before approving".into());
    }
    let next = ss::approve_request(&s, &request)?;
    let mut import = ss::read_shared_import_strict(db, repo.id)?;
    let existing_owner = import.chronology_approval_owner.as_deref();
    if existing_owner.is_some_and(|owner| !ss::logins_equal(owner, me)) {
        import.chronology_approvals.clear();
    }
    import.chronology_approval_owner = Some(me.into());
    import
        .chronology_approvals
        .retain(|r| !ss::logins_equal(&r.login, login));
    import.chronology_approvals.push(request);
    ss::write_shared_import(db, repo.id, &import)?;
    bump_lifecycle_generation(repo.id, root);
    Ok(ApproveJoinResult {
        structure: next,
        published: false,
        note: Some("automatic enrollment publication is pending".into()),
    })
}

fn read_join_request(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    login: &str,
) -> Result<Option<JoinRequest>, String> {
    if !ss::is_valid_request_login(login) {
        return Err("invalid join request login".into());
    }
    let path = request_rel_path(login);
    let Some(raw) = git_sync::show_file_capped(git, root, tip, &path, 4096)? else {
        return Ok(None);
    };
    let req: JoinRequest = serde_json::from_slice(&raw).map_err(|e| format!("{path}: {e}"))?;
    if !ss::logins_equal(login, &req.login) || !ss::is_valid_branch_name(&req.branch) {
        return Err(format!("{path}: invalid join request"));
    }
    Ok(Some(req))
}

fn finish_approval(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    login: &str,
    s: &ProjectStructure,
    tip: &str,
    import: &mut ss::SharedImport,
) -> Result<bool, String> {
    let Some(req) = import.chronology_approvals.first() else {
        return Ok(false);
    };
    if import
        .chronology_approval_owner
        .as_deref()
        .is_some_and(|owner| !ss::logins_equal(owner, login))
    {
        return Ok(false);
    }
    if s.participants
        .iter()
        .any(|p| ss::logins_equal(&p.login, &req.login) && same_branch(&p.branch, &req.branch))
    {
        import.chronology_approvals.remove(0);
        ss::write_shared_import(db, repo.id, import)?;
        return Ok(true);
    }
    if read_join_request(git, root, tip, &req.login)?
        .is_none_or(|current| current.branch != req.branch)
    {
        // A changed or withdrawn request is not the decision we queued.
        // Release the row so the owner can review a replacement.
        import.chronology_approvals.remove(0);
        ss::write_shared_import(db, repo.id, import)?;
        return Ok(true);
    }
    let Some(marker) = protocol_blob(git, root, tip)? else {
        // Complete first activation against the current (committed) roster;
        // do not create a branch containing a pre-proof positional snapshot.
        return Ok(false);
    };
    let (_, origin) = committed_origin(git, root, tip, s)?;
    let next = ss::approve_request(s, req)?;
    let plan = [
        bytes(STRUCTURE_REL_PATH, ss::serialize_structure(&next)),
        FileChange {
            rel_path: request_rel_path(&req.login).into(),
            content: None,
        },
    ];
    let dev = &s.main.dev_branch;
    if git_sync::rev_parse(git, root, &remote_ref(&req.branch))?.is_some() {
        // Existing branch stays untouched by enrollment setup. Subsequent
        // chronology proof/delivery uses the enrolled tip, never a rewind.
        publish(git, root, login, dev, tip, &plan)?;
    } else {
        verify_recovered_input(
            git,
            root,
            tip,
            &marker,
            plumb_pathspec(Role::Contributor, login, own_share_specs(db, repo.id)),
            s,
            &origin,
        )?;
        let (subject, body) = commit_message(login);
        let approved = git_sync::commit_files_onto_rev(
            git,
            root,
            tip,
            &plan,
            &format!("{subject}\n\n{body}"),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )?
        .ok_or("approval did not change the owner structure")?;
        let refs = [
            (approved.as_str(), dev.as_str(), Some(tip)),
            (approved.as_str(), req.branch.as_str(), None),
        ];
        let result = git_sync::push_refs_checked_atomic(git, root, REMOTE, &refs)
            .map_err(|e| e.to_string())?;
        check_push_results(refs.len(), &result)?;
    }
    // Keep the intent until the next fetch observes the exact enrollment.
    Ok(true)
}

fn verify_repo_origin(git: &GitBinary, root: &Path, repo: &Repository) -> Result<(), String> {
    verify_bound_origin(
        git,
        root,
        repo.github_name
            .as_deref()
            .ok_or("no bound GitHub repository")?,
    )
}

pub(in crate::sync) fn verify_bound_origin(
    git: &GitBinary,
    root: &Path,
    github: &str,
) -> Result<(), String> {
    // A standing background writer shall not follow a repointed origin or
    // a second pushurl. Errors here must not print a configured URL.
    if cfg!(test) {
        return Ok(()); // the origin in the isolated fixtures is local
    }
    verify_origin_urls(git, root, github)
}

pub(super) fn verify_origin_urls(git: &GitBinary, root: &Path, github: &str) -> Result<(), String> {
    for args in [
        &["remote", "get-url", "--all", "origin"][..],
        &["remote", "get-url", "--all", "--push", "origin"][..],
    ] {
        let out =
            git_sync::run_ok(git, root, args).map_err(|_| "cannot resolve the bound origin")?;
        let urls = std::str::from_utf8(&out.stdout).map_err(|_| "invalid bound origin")?;
        let mut urls = urls.lines();
        if !urls.next().is_some_and(|url| {
            // The two-install harness binds both clones to this exact
            // sibling. Exercise URL count and repointing checks in tests.
            #[cfg(test)]
            if root
                .parent()
                .is_some_and(|p| p.join("origin.git") == Path::new(url))
            {
                return true;
            }
            crate::git_ops::remote_matches_github(url, github)
        }) || urls.next().is_some()
        {
            return Err("origin does not match the single bound GitHub repository".into());
        }
    }
    Ok(())
}

pub(super) fn check_push_results(
    n: usize,
    results: &[(String, PushOutcome)],
) -> Result<(), String> {
    if results.len() == n
        && results
            .iter()
            .all(|(_, o)| matches!(o, PushOutcome::Pushed | PushOutcome::UpToDate))
    {
        Ok(())
    } else {
        Err(format!(
            "checked chronology publication did not land: {results:?}"
        ))
    }
}

/// The published branches of the project's members. The owner's has to be there:
/// it names the members and carries the chronology. A participant can delete or
/// rename theirs without a word; that used to stop the exchange for everybody
/// (T-000359), so it is left out once GitHub has said that it is gone.
pub(super) fn pin_enrolled(
    git: &GitBinary,
    root: &Path,
    structure: &ProjectStructure,
) -> Result<BTreeMap<String, String>, String> {
    let (pinned, missing) = enrolled_branches(git, root, structure)?;
    match missing.first() {
        Some(p) if !branches_received(root) => {
            Err(format!("origin/{}: missing enrolled tip", p.branch))
        }
        _ => Ok(pinned),
    }
}

pub(super) fn enrolled_branches<'a>(
    git: &GitBinary,
    root: &Path,
    structure: &'a ProjectStructure,
) -> Result<(BTreeMap<String, String>, Vec<&'a ss::Participant>), String> {
    let dev = &structure.main.dev_branch;
    let tip = git_sync::rev_parse(git, root, &remote_ref(dev))?
        .ok_or_else(|| format!("origin/{dev}: missing enrolled tip"))?;
    let mut pinned = BTreeMap::from([(dev.clone(), tip)]);
    let mut missing = Vec::new();
    for participant in &structure.participants {
        match git_sync::rev_parse(git, root, &remote_ref(&participant.branch))? {
            Some(tip) => _ = pinned.insert(participant.branch.clone(), tip),
            None => missing.push(participant),
        }
    }
    Ok((pinned, missing))
}

/// A chronology starts on every branch at once.
fn require_everyone(
    structure: &ProjectStructure,
    pinned: &BTreeMap<String, String>,
) -> Result<(), String> {
    let mut participants = structure.participants.iter();
    match participants.find(|p| !pinned.contains_key(&p.branch)) {
        Some(p) => Err(format!("origin/{}: missing enrolled tip", p.branch)),
        None => Ok(()),
    }
}

pub(super) fn check_writers(
    git: &GitBinary,
    root: &Path,
    structure: &ProjectStructure,
    pinned: &BTreeMap<String, String>,
    minimum: &str,
) -> Result<(), String> {
    for (login, branch) in std::iter::once((&structure.main.login, &structure.main.dev_branch))
        .chain(structure.participants.iter().map(|p| (&p.login, &p.branch)))
    {
        // A writer without a branch writes nothing.
        let Some(tip) = pinned.get(branch) else {
            continue;
        };
        let version = history_version(git, root, tip, login)?;
        if !version.as_deref().is_some_and(|v| version_gte(v, minimum)) {
            return Err(format!(
                "{login} on origin/{branch}: {} (need >= {minimum})",
                version.as_deref().unwrap_or("no committed version")
            ));
        }
    }
    Ok(())
}

pub(super) fn committed_origin(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    structure: &ProjectStructure,
) -> Result<(String, edit_history::ActivationOrigin), String> {
    let marker = protocol_blob(git, root, tip)?.ok_or_else(|| {
        chronology_wait(format!(
            "{PROTOCOL_PATH}: awaiting committed owner chronology"
        ))
    })?;
    let origin =
        edit_history::ActivationOrigin::find(git, root, tip, &marker, &structure.main.login)?;
    Ok((marker, origin))
}

/// Ordinary SDH cannot use absence of evidence to select its legacy
/// position-based transport. This uses the same pinned authority/gate as
/// maintenance, without publishing or mutating anything.
pub(super) fn require_published(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
) -> Result<(), String> {
    require_published_at(db, git, repo, root, "HEAD").map(|_| ())
}

pub(super) struct PublishedChronology {
    pub(super) marker: String,
    pub(super) structure: ProjectStructure,
    pub(super) origin: edit_history::ActivationOrigin,
    pub(super) heads: Vec<String>,
}

pub(super) fn require_published_at(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    head: &str,
) -> Result<PublishedChronology, String> {
    verify_repo_origin(git, root, repo)?;
    let (published, pinned) = require_published_refs(db, git, repo, root)?;
    require_committed_worktree_marker(git, root)?;
    if protocol_blob(git, root, head)?.as_deref() != Some(&published.marker) {
        return Err(chronology_wait(format!(
            "{PROTOCOL_PATH}: checkout awaits the canonical marker"
        )));
    }
    if published.origin.compact() && !pinned.values().any(|oid| oid == head) {
        require_compact_addresses(git, root, head)?;
    }
    Ok(published)
}

/// The caller verifies the bound origin. Only the writer additionally
/// requires a matching checkout and worktree marker.
pub(super) fn require_published_refs(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
) -> Result<(PublishedChronology, BTreeMap<String, String>), String> {
    let state = db.get_shared_state(repo.id).map_err(|e| e.to_string())?;
    let dev = ss::read_shared_import(db, repo.id)
        .pinned_dev_branch
        .or_else(|| {
            state
                .shared_mode
                .then(|| own_branch_of(db, repo.id))
                .flatten()
        })
        .ok_or_else(|| {
            chronology_wait(format!("{STRUCTURE_REL_PATH}: awaiting trusted enrollment"))
        })?;
    let tip = git_sync::rev_parse(git, root, &remote_ref(&dev))?
        .ok_or_else(|| chronology_wait(format!("origin/{dev}: awaiting fetched chronology")))?;
    let s = trusted_owner_structure(db, git, repo, root, &tip)?;
    if !same_branch(&s.main.dev_branch, &dev) {
        return Err(format!("origin/{dev}: canonical branch has changed"));
    }
    let (marker, origin) = committed_origin(git, root, &tip, &s)?;
    let pinned = pin_enrolled(git, root, &s)?;
    if pinned.get(&dev) != Some(&tip) {
        return Err(chronology_wait(format!(
            "origin/{dev}: canonical tip moved during proof"
        )));
    }
    check_writers(
        git,
        root,
        &s,
        &pinned,
        minimum_for_marker(git, root, &marker)?,
    )
    .map_err(chronology_wait)?;
    for (branch, oid) in &pinned {
        origin.check_held_tip(git, root, Some(branch), oid)?;
        if protocol_blob(git, root, oid)?.as_deref() != Some(&marker) {
            return Err(chronology_wait(format!(
                "origin/{branch}: awaiting verified chronology delivery"
            )));
        }
        if origin.compact() {
            require_compact_addresses(git, root, oid)?;
        }
    }
    Ok((
        PublishedChronology {
            marker,
            structure: s,
            origin,
            heads: pinned.values().cloned().collect(),
        },
        pinned,
    ))
}

pub(super) fn cancel_enrollment(db: &AppDb, id: i64) -> Result<(), String> {
    let mut import = ss::read_shared_import_strict(db, id)?;
    if import.first_project_sync.is_some()
        || import.pending_join.is_some()
        || import.pending_join_probe.is_some()
    {
        import.first_project_sync = None;
        import.pending_join = None;
        import.pending_join_probe = None;
        ss::write_shared_import(db, id, &import)?;
    }
    Ok(())
}

fn matches_first_sync(pass: &RepoPass, intent: &ss::PendingJoinProbe) -> bool {
    pass.repo.github_name.as_ref() == Some(&intent.github)
        && pass.login == intent.request.login
        && pass.own_branch.as_ref() == Some(&intent.request.branch)
        && pass.structure.as_ref().is_some_and(|s| {
            s.participants.iter().any(|p| {
                ss::logins_equal(&p.login, &pass.login) && p.branch == intent.request.branch
            })
        })
}

pub(super) fn complete_first_sync(db: &AppDb, pass: &RepoPass) {
    let id = pass.repo.id;
    let Ok(mut import) = ss::read_shared_import_strict(db, id) else {
        return;
    };
    if import
        .first_project_sync
        .as_ref()
        .is_some_and(|intent| matches_first_sync(pass, intent))
    {
        import.first_project_sync = None;
        if let Err(e) = ss::write_shared_import(db, id, &import) {
            eprintln!("[shared-sync] could not settle first project sync for {id}: {e}");
        }
    }
}

fn cancel_pending_join(db: &AppDb, id: i64) -> Result<(), String> {
    let mut import = ss::read_shared_import_strict(db, id)?;
    let had_request = import.pending_join.take().is_some();
    if import.pending_join_probe.take().is_some() || had_request {
        ss::write_shared_import(db, id, &import)?;
    }
    Ok(())
}

/// The owner has removed this participant, who has not asked to come back.
pub(super) fn removed(git: &GitBinary, pass: &RepoPass) -> bool {
    let Some(s) = pass.structure.as_ref() else {
        return false;
    };
    let asked = || {
        let dev = remote_ref(&s.main.dev_branch);
        read_join_request(git, &pass.root, &dev, &pass.login).is_ok_and(|req| req.is_some())
    };
    ss::is_former(s, &pass.login) && !asked()
}

/// T-000358: a removed participant asks the owner to take them back. Their sync
/// does not do it: it runs for other repositories as well.
pub fn ask_to_return(db: &AppDb, id: i64) -> Result<(), String> {
    let guard = specs_policy_guard(id);
    let _hold = guard.lock().unwrap();
    let repo = db.get_repository(id).map_err(|e| e.to_string())?;
    let root = repo_root(&repo)?;
    let state = db.get_shared_state(id).map_err(|e| e.to_string())?;
    if state.shared_status.as_deref() != Some(SharedStatus::Removed.as_str()) {
        return Err("nobody has removed this install".into());
    }
    let mut import = ss::read_shared_import_strict(db, id)?;
    import.pending_join_probe = Some(ss::PendingJoinProbe {
        github: repo.github_name.ok_or("no bound GitHub repository")?,
        request: JoinRequest {
            login: db.github_login().ok_or("the GitHub login is unknown")?,
            branch: own_branch_of(db, id).ok_or("no branch of your own is chosen")?,
        },
    });
    ss::write_shared_import(db, id, &import)?;
    bump_lifecycle_generation(id, &root);
    Ok(())
}

pub(super) fn remember_join_probe(
    db: &AppDb,
    git: &GitBinary,
    pass: &RepoPass,
) -> Result<(), String> {
    let id = pass.repo.id;
    let state = db.get_shared_state(id).map_err(|e| e.to_string())?;
    if state.shared_status.as_deref() == Some(SharedStatus::Removed.as_str()) {
        return Ok(());
    }
    let enrolled = state.shared_role.as_deref() == Some("contributor");
    if !ss::is_valid_request_login(&pass.login) || enrolled && pass.repo.project_id.is_some() {
        return Ok(());
    }
    let Some(branch) = own_branch_of(db, id) else {
        return Ok(());
    };
    let Some(github) = pass.repo.github_name.as_ref() else {
        return Ok(());
    };
    if verify_bound_origin(git, &pass.root, github).is_err() {
        return Ok(()); // The normal fetch reports a missing or unbound origin.
    }
    let mut import = ss::read_shared_import_strict(db, id)?;
    let probe = ss::PendingJoinProbe {
        github: github.clone(),
        request: JoinRequest {
            login: pass.login.clone(),
            branch,
        },
    };
    let remember_project =
        pass.repo.project_id.is_none() && import.first_project_sync.as_ref() != Some(&probe);
    let request_known = enrolled
        || import
            .pending_join
            .as_ref()
            .is_some_and(|intent| intent.github == probe.github && intent.request == probe.request)
        || import.pending_join_probe.as_ref() == Some(&probe);
    if request_known && !remember_project {
        return Ok(());
    }
    if remember_project {
        import.first_project_sync = Some(probe.clone());
    }
    if !request_known {
        import.pending_join = None;
        import.pending_join_probe = Some(probe);
    }
    ss::write_shared_import(db, id, &import)?;
    #[cfg(not(test))]
    crate::startup::wake_repo_chronology(id);
    Ok(())
}

/// Under the checkout guard: persist the click before publication, not the
/// discovery of a foreign checkout. Only the same enrollment can retry it.
pub(super) fn send_pending_join(
    db: &AppDb,
    git: &GitBinary,
    pass: &RepoPass,
    explicit: bool,
) -> Result<bool, String> {
    let id = pass.repo.id;
    let Some(s) = &pass.structure else {
        return Ok(false);
    };
    let Some(branch) = &pass.own_branch else {
        cancel_enrollment(db, id)?;
        return Ok(false);
    };
    let intent = ss::PendingJoin {
        github: pass.repo.github_name.clone().ok_or("missing repository")?,
        owner: s.main.clone(),
        request: JoinRequest {
            login: pass.login.clone(),
            branch: branch.clone(),
        },
    };
    let mut import = ss::read_shared_import_strict(db, id)?;
    let probe_matches = import
        .pending_join_probe
        .as_ref()
        .is_some_and(|probe| probe.github == intent.github && probe.request == intent.request);
    // See `ask_to_return`.
    let explicit = explicit && !ss::is_former(s, &pass.login);
    if !explicit && !(probe_matches || import.pending_join.as_ref() == Some(&intent)) {
        cancel_enrollment(db, id)?;
        return Ok(false);
    }
    if !pass.fetched {
        return Ok(false);
    }
    if import.pending_join.as_ref() != Some(&intent) || import.pending_join_probe.is_some() {
        import.pending_join = Some(intent.clone());
        import.pending_join_probe = None;
        ss::write_shared_import(db, id, &import)?;
    }
    let sent = publish_pending_request(db, git, pass)?;
    if sent && import.pending_join.is_some() {
        cancel_pending_join(db, id)?;
    }
    Ok(sent)
}

fn publish_pending_request(db: &AppDb, git: &GitBinary, pass: &RepoPass) -> Result<bool, String> {
    let (Some(structure), Some(own)) = (&pass.structure, &pass.own_branch) else {
        return Ok(false);
    };
    if !pass.net_ok || !ss::is_valid_request_login(&pass.login) {
        return Ok(false);
    }
    verify_repo_origin(git, &pass.root, &pass.repo)?;
    let dev = &structure.main.dev_branch;
    let Some(tip) = git_sync::rev_parse(git, &pass.root, &remote_ref(dev))? else {
        return if pass.fetched {
            Err("missing fetched owner branch".into())
        } else {
            Ok(false)
        };
    };
    let trusted = trusted_owner_structure(db, git, &pass.repo, &pass.root, &tip)?;
    if &trusted != structure
        || ss::derive_role(Some(&trusted), Some(&pass.login)) != Some(Role::Pending)
    {
        return Ok(false);
    }
    if read_join_request(git, &pass.root, &tip, &pass.login)
        .is_ok_and(|req| req.is_some_and(|req| req.branch == *own))
    {
        return Ok(true);
    }
    if !pass.fetched {
        return Ok(false);
    }
    let req = JoinRequest {
        login: pass.login.clone(),
        branch: own.clone(),
    };
    let body = serde_json::to_string_pretty(&req).map_err(|e| e.to_string())?;
    publish(
        git,
        &pass.root,
        &pass.login,
        dev,
        &tip,
        &[bytes(&request_rel_path(&pass.login), body)],
    )?;
    Ok(true)
}

fn publish_initial(
    db: &AppDb,
    git: &GitBinary,
    pass: &RepoPass,
    structure: &ProjectStructure,
    pinned: &BTreeMap<String, String>,
    canonical: &str,
) -> Result<String, String> {
    use crate::sync::edit_clocks::{parse_protocol, render_protocol};
    let root = &pass.root;
    let now = unix_now();
    let at = chrono::DateTime::from_timestamp(now, 0)
        .ok_or("invalid activation time")?
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut protocol = parse_protocol(render_protocol(&at, canonical).as_bytes())?;
    protocol.chronology = RECOVERED_CHRONOLOGY_VERSION;
    let scope = plumb_pathspec(Role::Contributor, &pass.login, pass.share_specs);
    let heads = pinned.values().cloned().collect::<BTreeSet<_>>();
    let editors = enrolled_editors(structure);
    let (_, trailer) = commit_message(&pass.login);
    let mut updates = Vec::new();
    for (branch, tip) in pinned {
        if protocol_blob(git, root, tip)?.is_some() {
            return Err(format!(
                "origin/{branch}: marker precedes verified owner activation"
            ));
        }
        let (mut changes, disputes) = edit_history::published_recovery_plan(
            git,
            root,
            tip,
            heads.clone(),
            scope.clone(),
            editors.clone(),
            true,
            now,
            None,
            false,
            Some(canonical),
            None,
        )?
        .into_initial(pinned)?;
        if !updates.is_empty() && protocol.disputed_reqs != disputes {
            return Err("activation plans disagree on disputed REQs".into());
        }
        protocol.disputed_reqs = disputes;
        changes.push(bytes(
            PROTOCOL_PATH,
            serde_json::to_string_pretty(&protocol).map_err(|e| e.to_string())?,
        ));
        if !same_branch(branch, &structure.main.dev_branch) {
            // The current owner structure may have arrived only on the
            // canonical ref. Do not copy a participant's worktree metadata.
            changes.push(bytes(
                STRUCTURE_REL_PATH,
                ss::serialize_structure(structure),
            ));
        }
        let subject = if same_branch(branch, &structure.main.dev_branch) {
            ACTIVATION_SUBJECT
        } else {
            HISTORY_REPAIR_SUBJECT
        };
        let next = git_sync::commit_files_onto_rev(
            git,
            root,
            tip,
            &changes,
            &format!("{subject}\n\n{trailer}"),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )?
        .ok_or("activation candidate did not change the pinned ref")?;
        updates.push((next, branch, tip));
    }
    if &pin_enrolled(git, root, structure)? != pinned {
        return Err("enrolled refs moved while preparing chronology".into());
    }
    let canonical_candidate = updates
        .iter()
        .find(|(_, branch, _)| same_branch(branch, &structure.main.dev_branch))
        .map(|(next, _, _)| next.as_str())
        .ok_or("missing owner activation candidate")?;
    let (marker, origin) = committed_origin(git, root, canonical_candidate, structure)?;
    let proof_heads = updates
        .iter()
        .map(|(next, _, _)| next.clone())
        .collect::<Vec<_>>();
    for (next, branch, _) in &updates {
        origin.check_held_tip(git, root, Some(branch), next)?;
        verify_recovered_input_with_proofs(
            git,
            root,
            next,
            &marker,
            scope.clone(),
            structure,
            &origin,
            &proof_heads,
        )?;
    }
    let refs: Vec<_> = updates
        .iter()
        .map(|(next, branch, tip)| (next.as_str(), branch.as_str(), Some(tip.as_str())))
        .collect();
    git_sync::push_refs_checked_atomic(git, root, REMOTE, &refs)
        .map_err(|e| e.to_string())
        .and_then(|results| check_push_results(refs.len(), &results))
        .map_err(|e| format!("{NOT_PUBLISHED}{e}"))?;
    // A successful push response is not yet a verified checkout. The event
    // is recorded only after the canonical result is re-observed below.
    git_sync::fetch_shared_heads(git, root).map_err(|e| format!("{NOT_PUBLISHED}{e}"))?;
    let observed = pin_enrolled(git, root, structure)?;
    if updates
        .iter()
        .any(|(next, branch, _)| observed.get(*branch) != Some(next))
    {
        return Err("enrolled refs changed before publication could be verified".into());
    }
    // Exact OID equality re-observes the same immutable tuples proved above.
    let detail = serde_json::json!({"kind": "chronology_activated", "sha": observed[&structure.main.dev_branch]});
    db.insert_sync_event(
        Some(pass.repo.id),
        "project_sync",
        &at,
        1,
        Some(&detail.to_string()),
    )
    .map_err(|e| e.to_string())?;
    Ok(observed[&structure.main.dev_branch].clone())
}

pub(super) fn minimum_for_marker(
    git: &GitBinary,
    root: &Path,
    marker: &str,
) -> Result<&'static str, String> {
    let protocol = crate::sync::edit_clocks::parse_protocol(&cat_blob(git, root, marker)?)?;
    Ok(match protocol.chronology {
        COMPACT_CHRONOLOGY_VERSION => COMPACT_MIN_VERSION,
        RECOVERED_CHRONOLOGY_VERSION => HISTORY_REPAIR_MIN_VERSION,
        _ => CHRONOLOGY_MIN_VERSION,
    })
}

enum CompactPublication {
    Published,
    // Fresh fetch observed exactly the v2 inputs, not just a failed push.
    Deferred(String),
}

#[allow(clippy::too_many_arguments)]
fn publish_compact(
    db: &AppDb,
    git: &GitBinary,
    pass: &RepoPass,
    structure: &ProjectStructure,
    pinned: &BTreeMap<String, String>,
    canonical: &str,
    marker: &str,
    origin: Option<&edit_history::ActivationOrigin>,
    refresh: &impl Fn() -> Result<(), String>,
) -> Result<CompactPublication, String> {
    let root = &pass.root;
    let prepared = prepare_compact(db, git, pass, structure, pinned, canonical, marker, origin);
    let push_error = match &prepared {
        Ok(updates) => {
            let refs = updates
                .iter()
                .map(|(next, branch, tip)| (next.as_str(), branch.as_str(), Some(tip.as_str())))
                .collect::<Vec<_>>();
            git_sync::push_refs_checked_atomic(git, root, REMOTE, &refs)
                .map_err(|e| e.to_string())
                .and_then(|result| check_push_results(refs.len(), &result))
                .err()
                .map(|e| format!("{NOT_PUBLISHED}{e}"))
        }
        Err(e) => Some(e.clone()),
    };
    let diagnostic = format!(
        "compact chronology: {}",
        push_error.as_deref().unwrap_or("publication not confirmed")
    );
    // Failed push (or lost response) is not proof that v2 is still current.
    let observed = refresh()
        .and_then(|()| pin_enrolled(git, root, structure))
        .map_err(|e| format!("{diagnostic}; cannot re-observe enrolled refs: {e}"))?;
    if prepared.is_ok_and(|updates| {
        updates
            .iter()
            .all(|(next, branch, _)| observed.get(*branch) == Some(next))
    }) {
        return Ok(CompactPublication::Published);
    }
    if observed == *pinned {
        return Ok(CompactPublication::Deferred(diagnostic));
    }
    Err(format!(
        "{diagnostic}; enrolled refs changed; retrying from fresh inputs"
    ))
}

#[allow(clippy::too_many_arguments)]
fn prepare_compact<'a>(
    db: &AppDb,
    git: &GitBinary,
    pass: &RepoPass,
    structure: &ProjectStructure,
    pinned: &'a BTreeMap<String, String>,
    canonical: &str,
    marker: &str,
    origin: Option<&edit_history::ActivationOrigin>,
) -> Result<Vec<(String, &'a String, &'a String)>, String> {
    let root = &pass.root;
    check_writers(git, root, structure, pinned, COMPACT_MIN_VERSION)?;
    let mut protocol = crate::sync::edit_clocks::parse_protocol(&cat_blob(git, root, marker)?)?;
    let subject = if origin.is_some() {
        edit_history::COMPACT_SUBJECT
    } else {
        protocol.baseline_commit = canonical.into();
        protocol.activated_at =
            chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        edit_history::COMPACT_RECOVERY_SUBJECT
    };
    protocol.chronology = COMPACT_CHRONOLOGY_VERSION;
    let protocol = serde_json::to_string_pretty(&protocol).map_err(|e| e.to_string())?;
    let scope = plumb_pathspec(Role::Contributor, &pass.login, pass.share_specs);
    let tips: BTreeSet<_> = pinned.values().cloned().collect();
    let enrolled = enrolled_editors(structure);
    let (_, body) = commit_message(&pass.login);
    let mut updates = Vec::new();
    let template = db
        .get_template_file("_global", ".gitattributes.tmpl")
        .map_err(|e| e.to_string())?
        .map(|t| t.content)
        .unwrap_or_default();
    let attrs = [template.trim_end(), &SHARED_ATTRIBUTE_LINES.join("\n")].join("\n");
    for (branch, tip) in pinned {
        let input = protocol_at(git, root, tip)?;
        if origin.is_some() && input.as_ref().map(|(oid, _)| oid.as_str()) != Some(marker) {
            return Err(format!(
                "origin/{branch}: awaiting verified v2 delivery before conversion"
            ));
        }
        if input.is_some_and(|(_, protocol)| protocol.compact()) {
            return Err(format!("origin/{branch}: won't replace a compact marker"));
        }
        let mut changes = edit_history::compact_changes(
            git,
            root,
            tip,
            tips.clone(),
            scope.clone(),
            enrolled.clone(),
            origin,
            origin.is_none().then_some(canonical),
        )?;
        changes.extend(retired_tombstones(git, root, tip, &tips, &changes)?);
        let existing = git_sync::show_file(git, root, tip, ".gitattributes")?;
        let existing = existing
            .as_deref()
            .map(std::str::from_utf8)
            .transpose()
            .map_err(|e| format!("{branch}:.gitattributes: {e}"))?
            .unwrap_or_default();
        let rendered = super::super::managed_block::render_managed_block(&attrs, existing);
        changes.push(bytes(".gitattributes", rendered));
        changes.push(bytes(PROTOCOL_PATH, protocol.clone()));
        let next = git_sync::commit_files_onto_rev(
            git,
            root,
            tip,
            &changes,
            &format!("{subject}\n\n{body}"),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )?
        .ok_or("compact chronology candidate did not change its pinned ref")?;
        updates.push((next, branch, tip));
    }
    let next = updates
        .iter()
        .find(|(_, branch, _)| *branch == &structure.main.dev_branch)
        .ok_or("missing compact owner candidate")?;
    let (new_marker, new_origin) = committed_origin(git, root, &next.0, structure)?;
    let proofs = updates
        .iter()
        .map(|(next, _, _)| next.clone())
        .collect::<Vec<_>>();
    for candidate in &proofs {
        require_compact_addresses(git, root, candidate)?;
        verify_recovered_input_with_proofs(
            git,
            root,
            candidate,
            &new_marker,
            scope.clone(),
            structure,
            &new_origin,
            &proofs,
        )?;
        verify_compact_attributes(git, root, candidate)?;
    }
    if pin_enrolled(git, root, structure)? != *pinned
        || pinned.get(&structure.main.dev_branch).map(String::as_str) != Some(canonical)
    {
        return Err("enrolled refs moved while preparing compact chronology".into());
    }
    Ok(updates)
}

/// T-000355: an old journal that outlived its file, which no enrolled branch
/// has any more. The files decide the new start, so there is no path left whose
/// conversion would carry the journal away, and the candidate refused itself
/// for it. While a branch still has the file, the journal stays and refuses.
fn retired_tombstones(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    tips: &BTreeSet<String>,
    changes: &[FileChange],
) -> Result<Vec<FileChange>, String> {
    use crate::sync::edit_clocks::{is_compact_address, ClockLedger};
    let handled: HashSet<_> = changes.iter().map(|c| c.rel_path.as_path()).collect();
    let mut files = BTreeMap::new();
    for (path, (_, oid)) in clock_inventory(git, root, tip)? {
        if is_compact_address(&path) || handled.contains(Path::new(&path)) {
            continue;
        }
        if let Ok(ledger) = ClockLedger::parse_at(&cat_blob(git, root, &oid)?, &path) {
            files.insert(path, ledger.file);
        }
    }
    let wanted: Vec<String> = files.values().cloned().collect();
    let mut present = BTreeSet::new();
    for tip in tips {
        present.extend(ls_tree(git, root, tip, &wanted)?.into_keys());
    }
    Ok(files
        .into_iter()
        .filter(|(_, file)| !present.contains(file))
        .map(|(journal, _)| FileChange {
            rel_path: journal.into(),
            content: None,
        })
        .collect())
}

fn verify_compact_attributes(git: &GitBinary, root: &Path, rev: &str) -> Result<(), String> {
    use crate::sync::edit_clocks::{compact_ledger_path, CLOCKS_DIR};
    let ledgers = ls_tree(git, root, rev, &[CLOCKS_DIR.into()])?;
    let probe = compact_ledger_path("docs/todo-notes.md")?;
    let expected: Vec<_> = ledgers
        .keys()
        .map(String::as_str)
        .chain([probe.as_str()])
        .map(|path| (path, "sdhclocks"))
        .chain(IMPORT_FILES.iter().map(|path| (*path, "sdh")))
        .collect();
    let paths: Vec<_> = expected.iter().map(|(path, _)| *path).collect();
    let actual = git_sync::merge_attributes_at(git, root, rev, &paths)?;
    let expected: String = expected
        .iter()
        .map(|(path, driver)| format!("{path}\0merge\0{driver}\0"))
        .collect();
    if actual != expected.as_bytes() {
        return Err(format!("{rev}: incorrect merge attributes"));
    }
    Ok(())
}

fn ensure_reachable_history(
    git: &GitBinary,
    root: &Path,
    s: &ProjectStructure,
) -> Result<bool, String> {
    if !git_sync::is_shallow(git, root)? {
        return Ok(true);
    }
    let pinned = pin_enrolled(git, root, s)?;
    let branches: Vec<_> = pinned.keys().map(String::as_str).collect();
    git_sync::deepen_enrolled_heads(git, root, &branches).map_err(|e| e.to_string())?;
    Ok(!git_sync::is_shallow(git, root)?)
}
