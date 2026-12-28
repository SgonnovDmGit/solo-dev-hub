//! T-000347: a background pass spawns some twenty Git processes even when it
//! has nothing to do. Skip it while neither the published branches, the
//! checkout nor the project links have moved since the last settled pass.
//!
//! The published branches come from one GitHub query for the whole portfolio,
//! made by the frontend. They only decide whether to look: every pass that does
//! run still fetches and proves its own refs.
use super::maintenance::{maintenance_status, ChronologyAttempt};
use super::*;
use std::sync::LazyLock;

type Heads = BTreeMap<String, String>;

/// One missed poll is fine; without a recent answer nothing is skipped.
const FRESH: Duration = Duration::from_secs(75);
/// A pass also runs now and then for whatever the key does not name.
const RECHECK: Duration = Duration::from_secs(300);

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Key {
    published: Heads,
    checkout: String,
    projects: u64,
    resets: (u64, u64),
}

#[derive(Debug, serde::Deserialize)]
pub struct PublishedHeads {
    pub repo: String,
    /// `None` when the list was not complete.
    pub heads: Option<Heads>,
    /// `None` when GitHub did not say.
    pub public: Option<bool>,
}

static PUBLISHED: LazyLock<Mutex<HashMap<String, (Heads, Instant)>>> =
    LazyLock::new(Default::default);
static SETTLED: LazyLock<Mutex<HashMap<i64, (Key, Instant)>>> = LazyLock::new(Default::default);
/// How often everything and each repository was told to look again. Part of the
/// key, so a reset that lands during a pass is not lost when the pass settles.
static RESETS: LazyLock<Mutex<(u64, HashMap<i64, u64>)>> = LazyLock::new(Default::default);

/// The repositories whose branches are worth asking about.
pub(crate) fn targets(db: &AppDb) -> Vec<String> {
    let repos: Vec<String> = db
        .list_all_repos()
        .unwrap_or_default()
        .into_iter()
        .filter(|repo| repo.local_path.is_some() && is_shared_repo(db, repo.id))
        .filter_map(|repo| repo.github_name)
        .collect();
    public_hold::asked(&repos);
    repos
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    /// A known repository moved: worth starting a pass now.
    pub moved: bool,
    /// One became public or private: the interface shows it.
    pub visibility: bool,
}

pub(crate) fn observe(db: &AppDb, answers: Vec<PublishedHeads>) -> Seen {
    let mut seen = Seen::default();
    for answer in answers {
        if let Some(public) = answer.public {
            let changed = public_hold::observe(db, &answer.repo, public).unwrap_or(false);
            public_hold::answered(&answer.repo);
            if changed {
                forget_named(db, &answer.repo);
                seen.visibility = true;
            }
        }
        let Some(heads) = answer.heads else { continue };
        let old = PUBLISHED.lock().unwrap().insert(
            answer.repo.to_ascii_lowercase(),
            (heads.clone(), Instant::now()),
        );
        seen.moved |= old.is_some_and(|(old, _)| old != heads);
    }
    seen
}

/// The same for every checkout of one GitHub repository.
pub(crate) fn forget_named(db: &AppDb, github_name: &str) {
    for repo in db.list_all_repos().unwrap_or_default() {
        if repo
            .github_name
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(github_name))
        {
            forget(repo.id);
        }
    }
}

/// The user changed something: look at every repository again.
pub(crate) fn forget_all() {
    RESETS.lock().unwrap().0 += 1;
}

/// Something happened to one repository. The others stay settled: with twenty
/// of them there is always one, and none would ever rest.
pub(crate) fn forget(id: i64) {
    *RESETS.lock().unwrap().1.entry(id).or_insert(0) += 1;
}

pub(crate) fn key(db: &AppDb, attempt: &ChronologyAttempt) -> Option<Key> {
    let repo = db.get_repository(attempt.id).ok()?;
    Some(Key {
        published: published(&repo)?,
        checkout: checkout(&attempt.root)?,
        projects: db.background_fingerprint(attempt.id).ok()?,
        resets: {
            let resets = RESETS.lock().unwrap();
            (resets.0, resets.1.get(&attempt.id).copied().unwrap_or(0))
        },
    })
}

fn published(repo: &Repository) -> Option<Heads> {
    let name = repo.github_name.as_ref()?.to_ascii_lowercase();
    let known = PUBLISHED.lock().unwrap();
    let (heads, at) = known.get(&name)?;
    (at.elapsed() < FRESH).then(|| heads.clone())
}

/// The part of `project_rest`'s comparison only a shared repository has. `None`
/// until its chronology has been looked at.
pub(in crate::sync) fn project_part(
    db: &AppDb,
    repo: &Repository,
    root: &Path,
) -> Option<impl std::hash::Hash> {
    let outcome = maintenance::last_outcome(repo.id)?;
    if renews_evidence(db, repo.id) {
        return None;
    }
    let resets = RESETS.lock().unwrap();
    let resets = (resets.0, resets.1.get(&repo.id).copied());
    Some((published(repo)?, checkout(root)?, resets, outcome))
}

/// The first check after a start reads long histories in portions. A project
/// pass meanwhile only puts itself off and is repeated in full afterwards.
pub(in crate::sync) fn history_unread(db: &AppDb, repo: &Repository) -> bool {
    repo.local_path.is_some()
        && is_shared_repo(db, repo.id)
        && maintenance::last_outcome(repo.id).is_none_or(|outcome| outcome.reading)
}

/// A contributor's remote requirements need their evidence renewed by the pass
/// itself (T-000344).
fn renews_evidence(db: &AppDb, id: i64) -> bool {
    let owner = db.get_shared_state(id).is_ok_and(|state| state.shared_mode);
    !owner && super::super::topology::has_source(db, id).unwrap_or(true)
}

/// Waiting for other installations, or for the user to free the checkout: both
/// show in the key, and trying again meanwhile changes nothing.
fn finished(status: &ChronologyStatus) -> bool {
    matches!(status.state, "verified" | "blocked") || matches!(status.phase, "writers" | "checkout")
}

/// The committed state of the checkout, read without spawning Git. `None` for a
/// linked worktree, whose refs live elsewhere: such a repository is never skipped.
pub(in crate::sync) fn checkout(root: &Path) -> Option<String> {
    let git = root.join(".git");
    let head = std::fs::read_to_string(git.join("HEAD")).ok()?;
    let stamp = |rel: &str| {
        std::fs::metadata(git.join(rel))
            .ok()
            .map(|m| (m.len(), m.modified().ok()))
    };
    let branch = head
        .trim()
        .strip_prefix("ref: ")
        .and_then(|name| std::fs::read_to_string(git.join(name)).ok());
    let state = [
        "index",
        "packed-refs",
        "config",
        "logs/HEAD",
        "MERGE_HEAD",
        "rebase-merge",
        "rebase-apply",
    ]
    .map(stamp);
    let marker = std::fs::metadata(root.join(PROTOCOL_PATH))
        .ok()
        .map(|m| (m.len(), m.modified().ok()));
    Some(format!("{head}{branch:?}{state:?}{marker:?}"))
}

pub(crate) fn may_skip(db: &AppDb, attempt: &ChronologyAttempt) -> bool {
    if renews_evidence(db, attempt.id) || maintenance::has_deferred(attempt.id) {
        return false;
    }
    let settled = SETTLED.lock().unwrap().get(&attempt.id).cloned();
    settled
        .is_some_and(|(old, at)| at.elapsed() < RECHECK && key(db, attempt).as_ref() == Some(&old))
}

/// Remember a pass that ended with nothing left to do. `before` was read before
/// it: if anything moved meanwhile, the next pass has to look again.
pub(crate) fn settle(db: &AppDb, attempt: &ChronologyAttempt, before: Option<Key>) {
    let status = maintenance_status(db, attempt.id);
    let done = finished(&status);
    let after = key(db, attempt);
    let mut settled = SETTLED.lock().unwrap();
    match before.filter(|key| done && Some(key) == after.as_ref()) {
        Some(key) => settled.insert(attempt.id, (key, Instant::now())),
        None => settled.remove(&attempt.id),
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_settled_repository_is_skipped_until_something_moves() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/dev\n").unwrap();
        std::fs::write(root.join(".git/refs/heads/dev"), "aaa\n").unwrap();
        let db = AppDb::new(":memory:".into()).unwrap();
        db.set_setting("github_login", "owner").unwrap();
        let project = db.create_project("shared", None, "standard").unwrap();
        let repo = db
            .upsert_repository("owner/quiet-repo", None, None, None, None, None)
            .unwrap();
        db.bump_repo_id(repo.id);
        let repo = db.list_all_repos().unwrap().remove(0);
        db.assign_repository(repo.id, Some(project.id), Some("server"))
            .unwrap();
        db.set_repo_local_path(repo.id, root.to_str()).unwrap();
        db.set_shared_mode(repo.id, true).unwrap();
        let attempt = maintenance_candidates(&db).remove(0);
        let see = |oid: &str| {
            observe(
                &db,
                vec![PublishedHeads {
                    repo: "Owner/Quiet-Repo".into(),
                    heads: Some(Heads::from([("dev".into(), oid.into())])),
                    public: None,
                }],
            )
            .moved
        };
        let settle_now = || {
            maintenance::fixture_verified(&attempt);
            settle(&db, &attempt, key(&db, &attempt));
        };

        settle_now();
        assert!(!may_skip(&db, &attempt), "GitHub has not answered yet");
        assert!(!see("aaa"));
        settle_now();
        assert!(may_skip(&db, &attempt));

        assert!(see("bbb"), "a teammate pushed");
        assert!(!may_skip(&db, &attempt));
        settle_now();
        assert!(may_skip(&db, &attempt));

        std::fs::write(root.join(".git/refs/heads/dev"), "ccc\n").unwrap();
        assert!(!may_skip(&db, &attempt), "a local commit");
        settle_now();

        db.create_project("another", None, "standard").unwrap();
        assert!(!may_skip(&db, &attempt), "the project links changed");
        settle_now();
        assert!(may_skip(&db, &attempt));

        forget_all();
        assert!(!may_skip(&db, &attempt), "the user attached a folder");
        settle_now();
        forget(repo.id);
        assert!(!may_skip(&db, &attempt), "the user changed shared mode");
        settle_now();

        let other = db
            .upsert_repository("owner/busy-repo", None, None, None, None, None)
            .unwrap();
        db.bump_repo_id(other.id);
        let other = db.list_all_repos().unwrap();
        let other = other.iter().find(|r| r.id != repo.id).unwrap().id;
        settle_now();
        forget(other);
        db.set_shared_status(other, Some("needs_manual_merge"))
            .unwrap();
        db.set_setting("anything", "else").unwrap();
        assert!(may_skip(&db, &attempt), "another repository is busy");
        db.assign_repository(other, Some(project.id), Some("client"))
            .unwrap();
        assert!(!may_skip(&db, &attempt), "a new neighbour");
        settle_now();
        db.set_shared_status(repo.id, Some("needs_manual_merge"))
            .unwrap();
        assert!(!may_skip(&db, &attempt), "its own status changed");

        for during in [&(|| _ = see("ddd")) as &dyn Fn(), &|| forget(repo.id)] {
            let before = key(&db, &attempt);
            during();
            maintenance::fixture_verified(&attempt);
            settle(&db, &attempt, before);
            assert!(!may_skip(&db, &attempt), "it moved during the pass");
            settle_now();
            assert!(may_skip(&db, &attempt));
        }
    }
}
