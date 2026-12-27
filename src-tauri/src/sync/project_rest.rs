//! T-000347: an automatic pass over a project costs hundreds of Git processes
//! even when nothing has changed since the last one. Skip it while the files,
//! the checkouts, the published branches and the settings it reads are the same.
//!
//! The comparison only reads the database and file metadata. Whatever it cannot
//! see is caught by a full pass every `RECHECK`; a manual sync never rests.
use super::shared::{self, SharedStatus};
use crate::db::AppDb;
use crate::models::Repository;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const RECHECK: Duration = Duration::from_secs(4 * 60 * 60);
/// More files than this is not documentation: such a repository never rests.
const MAX_FILES: usize = 50_000;

/// What the sync reads or writes in a checkout, besides the files at its root.
const DIRS: [&str; 4] = ["docs", ".sdh", ".claude", ".git/refs/heads"];

/// Keyed by the database too: test fixtures share a process.
type Settled = LazyLock<Mutex<HashMap<(usize, i64), (u64, Instant)>>>;
static PROJECTS: Settled = LazyLock::new(Default::default);
static COMMITS: Settled = LazyLock::new(Default::default);

fn slot(db: &AppDb, id: i64) -> (usize, i64) {
    (Arc::as_ptr(&db.conn) as usize, id)
}

fn rests(settled: &Settled, db: &AppDb, id: i64, key: Option<u64>) -> bool {
    let settled = settled.lock().unwrap();
    let old = settled.get(&slot(db, id));
    key.is_some() && old.is_some_and(|(old, at)| Some(*old) == key && at.elapsed() < RECHECK)
}

fn settle(settled: &Settled, db: &AppDb, id: i64, key: Option<u64>) {
    let mut settled = settled.lock().unwrap();
    match key {
        Some(key) => settled.insert(slot(db, id), (key, Instant::now())),
        None => settled.remove(&slot(db, id)),
    };
}

pub(super) fn project_rests(db: &AppDb, project: i64, key: Option<u64>) -> bool {
    rests(&PROJECTS, db, project, key)
}

/// `before` was read ahead of the pass: a pass that changed anything, or that
/// was overtaken by a change, is followed by one more.
pub(super) fn settle_project(db: &AppDb, project: i64, before: Option<u64>, after: Option<u64>) {
    settle(&PROJECTS, db, project, before.filter(|_| before == after));
}

pub(super) fn commit_rests(db: &AppDb, repo: i64, key: Option<u64>) -> bool {
    rests(&COMMITS, db, repo, key)
}

pub(super) fn settle_commit(db: &AppDb, repo: i64, key: Option<u64>) {
    settle(&COMMITS, db, repo, key);
}

/// A history that never gets read must not hold the automatic sync for good.
const HISTORY_WAIT: Duration = Duration::from_secs(30 * 60);
static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The pass would put itself off and be repeated as soon as the history is read.
pub(super) fn waits_for_history(db: &AppDb, project: i64) -> bool {
    // Phase A also visits the servers this project exchanges requirements with.
    let own = db.list_repos_by_project(Some(project)).unwrap_or_default();
    let neighbors = super::project_sync::local_req_git_neighbors(db, project);
    STARTED.elapsed() < HISTORY_WAIT
        && neighbors
            .into_iter()
            .filter_map(|id| db.get_repository(id).ok())
            .chain(own)
            .any(|repo| shared::quiet::history_unread(db, &repo))
}

/// Everything an automatic pass of `project` depends on. `None`: it cannot be
/// told, or a repository still has work to finish.
pub(super) fn project_key(db: &AppDb, project: i64, home: Option<&Path>) -> Option<u64> {
    let mut repos: BTreeMap<i64, Repository> = BTreeMap::new();
    let own = db.list_repos_by_project(Some(project)).ok()?;
    let mut add = |repo: Repository| _ = repos.insert(repo.id, repo);
    // Requirements, contracts and codices travel along these links.
    let linked = db.list_project_microservices(project).ok()?;
    let parents = db.list_parents_of_microservice(project).ok()?;
    let is_codex = |id| db.get_project(id).is_ok_and(|p| p.project_type == "codex");
    let codex = is_codex(project);
    for id in linked.into_iter().chain(parents.into_iter().map(|p| p.id)) {
        if codex || is_codex(id) {
            let repos = db.list_repos_by_project(Some(id)).ok()?;
            repos.into_iter().for_each(&mut add);
        } else {
            // A missing server repository is reported by the pass itself.
            db.server_repo_of_microservice(id).map(&mut add).ok();
        }
    }
    for repo in own {
        let peers = db.peers_of_repo(repo.id).ok()?;
        let vertical = db.vertical_inoutbox_neighbors(repo.id).ok()?;
        peers.into_iter().chain(vertical).for_each(&mut add);
        add(repo);
    }
    let mut hasher = DefaultHasher::new();
    db.rules_fingerprint().ok()?.hash(&mut hasher);
    if let Some(home) = home {
        // Only what a sync reads there: other files beside them are rewritten
        // all the time while Claude Code or its editor extension is running.
        let claude = home.join(".claude");
        let rules = std::fs::metadata(claude.join("CLAUDE.md")).ok();
        rules
            .map(|m| (m.len(), m.modified().ok()))
            .hash(&mut hasher);
        stamp_files(&claude.join("skills"), &["."], &mut hasher)?;
    }
    for repo in repos.values() {
        repo_key(db, repo)?.hash(&mut hasher);
        if let Some(root) = &repo.local_path {
            let codex = db.codex_source_path_for_repo(repo.id).ok()?;
            // The documentation is already covered.
            if !codex.starts_with("docs/") {
                stamp_files(Path::new(root), &[codex.as_str()], &mut hasher)?;
            }
        }
    }
    Some(hasher.finish())
}

/// One repository as a pass sees it.
pub(super) fn repo_key(db: &AppDb, repo: &Repository) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    repo.id.hash(&mut hasher);
    db.background_fingerprint(repo.id).ok()?.hash(&mut hasher);
    let Some(root) = repo.local_path.as_deref().map(Path::new) else {
        return Some(hasher.finish());
    };
    if shared::is_shared_repo(db, repo.id) {
        // These end with a retry, not with a change somewhere.
        let status = db.get_shared_state(repo.id).ok()?.shared_status;
        let retried = [
            SharedStatus::FetchFailed,
            SharedStatus::PushFailed,
            SharedStatus::Blocked,
        ];
        if retried
            .iter()
            .any(|s| status.as_deref() == Some(s.as_str()))
        {
            return None;
        }
        shared::quiet::project_part(db, repo, root)?.hash(&mut hasher);
    } else if root.join(".git").exists() {
        shared::quiet::checkout(root)?.hash(&mut hasher);
    }
    stamp_files(root, &DIRS, &mut hasher)?;
    Some(hasher.finish())
}

/// Names, sizes and times of the files directly in `root` and anywhere below
/// `dirs`. Links are not followed.
fn stamp_files(root: &Path, dirs: &[&str], hasher: &mut DefaultHasher) -> Option<()> {
    let mut files = 0;
    let mut pending: Vec<(PathBuf, bool)> = vec![(root.to_path_buf(), false)];
    pending.extend(dirs.iter().map(|dir| (root.join(dir), true)));
    while let Some((dir, deep)) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry.ok()?;
            let meta = entry.metadata().ok()?;
            if meta.is_dir() {
                if deep {
                    pending.push((entry.path(), true));
                }
                continue;
            }
            found.push((entry.file_name(), meta.len(), meta.modified().ok()));
        }
        files += found.len();
        if files > MAX_FILES {
            return None;
        }
        found.sort();
        (dir, found).hash(hasher);
    }
    Some(())
}
