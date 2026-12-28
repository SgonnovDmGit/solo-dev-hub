//! T-000345: a shared repository that became public receives nothing more from
//! SDH until its owner says so. Tasks, bugs and requirements were written for a
//! private audience.
//!
//! The visibility comes with the branch query of `quiet`. The last known value
//! survives a restart and a missing answer; a value nobody has ever seen holds
//! nothing. `git_sync` refuses every push of a held repository, the passes stop
//! earlier so that they do not build commits nobody may publish.
use super::*;
use crate::git_sync::github;
use rusqlite::{Connection, OptionalExtension};
use std::sync::LazyLock;

const SETTING: &str = "shared_visibility";
/// Start of the refusal a held push ends with.
pub(crate) const HELD: &str = "the repository is public: ";

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Known {
    #[serde(default)]
    public: bool,
    /// The owner agreed to share with everybody. Ends with the publicity.
    #[serde(default)]
    allowed: bool,
}

fn load(conn: &Connection) -> rusqlite::Result<BTreeMap<String, Known>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [SETTING],
            |row| row.get(0),
        )
        .optional()?;
    Ok(json
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

fn key(github_name: &str) -> String {
    github_name.trim().to_ascii_lowercase()
}

/// Returns whether anything changed.
fn update(db: &AppDb, github_name: &str, change: impl Fn(&mut Known)) -> Result<bool, String> {
    let conn = db.conn.lock().unwrap();
    let mut all = load(&conn).map_err(|e| e.to_string())?;
    let known = all.entry(key(github_name)).or_default();
    let before = known.clone();
    change(known);
    if *known == before {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![SETTING, serde_json::to_string(&all).unwrap()],
    )
    .map_err(|e| e.to_string())?;
    Ok(true)
}

pub(crate) fn held_on(conn: &Connection, github_name: &str) -> rusqlite::Result<bool> {
    Ok(load(conn)?
        .get(&key(github_name))
        .is_some_and(|known| known.public && !known.allowed))
}

pub(super) fn is_public(db: &AppDb, github_name: &str) -> bool {
    load(&db.conn.lock().unwrap())
        .ok()
        .and_then(|all| all.get(&key(github_name)).cloned())
        .is_some_and(|known| known.public)
}

/// An unreadable database holds: it cannot prove that publishing is allowed.
pub(crate) fn held(db: &AppDb, github_name: Option<&str>) -> bool {
    github_name.is_some_and(|name| held_on(&db.conn.lock().unwrap(), name).unwrap_or(true))
}

/// What GitHub says now. A repository that is private again starts over.
pub(crate) fn observe(db: &AppDb, github_name: &str, public: bool) -> Result<bool, String> {
    update(db, github_name, |known| {
        known.public = public;
        known.allowed &= public;
    })
}

/// The owner agreed, here or on another installation.
pub(crate) fn allow(db: &AppDb, github_name: &str) -> Result<bool, String> {
    update(db, github_name, |known| {
        *known = Known {
            public: true,
            allowed: true,
        }
    })
}

/// Goes into the published structure: contributors may not decide for the owner.
pub(crate) fn allowed(db: &AppDb, github_name: &str) -> bool {
    load(&db.conn.lock().unwrap())
        .ok()
        .and_then(|all| all.get(&key(github_name)).cloned())
        .is_some_and(|known| known.public && known.allowed)
}

/// Is the repository still held after looking for the owner's decision in the
/// branch the owner publishes?
pub(super) fn still_held(db: &AppDb, git: &GitBinary, repo: &Repository, root: &Path) -> bool {
    let Some(name) = repo.github_name.as_deref() else {
        return false;
    };
    if !held(db, Some(name)) {
        return false;
    }
    let import = ss::read_shared_import(db, repo.id);
    let Some(dev) = import
        .pinned_dev_branch
        .or(import.published_owner_branch)
        .or_else(|| db.get_autocommit_branch(repo.id).ok().flatten())
    else {
        return true;
    };
    let login = db.github_login().unwrap_or_default();
    let git = &github::for_repo(git, db, repo, &login);
    if git_sync::fetch(git, root, REMOTE).is_err() {
        return true;
    }
    let agreed = git_sync::rev_parse(git, root, &remote_ref(&dev))
        .ok()
        .flatten()
        .and_then(|tip| trusted_owner_structure(db, git, repo, root, &tip).ok())
        .is_some_and(|structure| structure.public_ok);
    !(agreed && allow(db, name).is_ok())
}

/// Switching shared mode off while held: publish the deletion of `.sdh/` on top
/// of what GitHub has. Local commits hold documents nobody agreed to publish.
pub(super) fn publish_removal(
    git: &GitBinary,
    root: &Path,
    branches: &[String],
    login: &str,
) -> Result<(), String> {
    git_sync::fetch(git, root, REMOTE).map_err(|e| e.to_string())?;
    let sdh = sdh_tracked_paths();
    let (_, body) = commit_message(login);
    let mut next = Vec::new();
    for branch in branches {
        let Some(tip) = git_sync::rev_parse(git, root, &remote_ref(branch))? else {
            continue;
        };
        let changes: Vec<FileChange> = ls_tree(git, root, &tip, &sdh)?
            .into_keys()
            .map(|path| FileChange {
                rel_path: path.into(),
                content: None,
            })
            .collect();
        if changes.is_empty() {
            continue;
        }
        if let Some(commit) = git_sync::commit_files_onto_rev(
            git,
            root,
            &tip,
            &changes,
            &format!("{REMOVAL_SUBJECT}\n\n{body}"),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )? {
            next.push((commit, branch, tip));
        }
    }
    if next.is_empty() {
        return Ok(());
    }
    let refs: Vec<_> = next
        .iter()
        .map(|(commit, branch, tip)| (commit.as_str(), branch.as_str(), Some(tip.as_str())))
        .collect();
    let results = git_sync::push_refs_checked(&github::for_removal(git), root, REMOTE, &refs)
        .map_err(|e| e.to_string())?;
    if results
        .iter()
        .all(|(_, o)| matches!(o, PushOutcome::Pushed | PushOutcome::UpToDate))
    {
        Ok(())
    } else {
        Err(format!("{results:?}"))
    }
}

/// How long a push right after the start waits for the first answer.
const FIRST_ANSWER: Duration = Duration::from_secs(75);

#[derive(Default)]
struct Answers {
    asked: Option<HashSet<String>>,
    seen: HashSet<String>,
}

static ANSWERS: LazyLock<(Instant, Mutex<Answers>)> =
    LazyLock::new(|| (Instant::now(), Mutex::default()));

impl Answers {
    fn awaited(&self, name: &str) -> bool {
        self.asked.as_ref().is_none_or(|asked| asked.contains(name)) && !self.seen.contains(name)
    }
}

pub(super) fn asked(repos: &[String]) {
    ANSWERS.1.lock().unwrap().asked = Some(repos.iter().map(|r| key(r)).collect());
}

pub(super) fn answered(github_name: &str) {
    ANSWERS.1.lock().unwrap().seen.insert(key(github_name));
}

/// The repository may have become public while SDH was not running.
pub(crate) fn await_first_answer(github_name: &str) {
    if cfg!(test) {
        return;
    }
    let name = key(github_name);
    while ANSWERS.0.elapsed() < FIRST_ANSWER && ANSWERS.1.lock().unwrap().awaited(&name) {
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> AppDb {
        AppDb::new(PathBuf::from(":memory:")).unwrap()
    }

    #[test]
    fn a_public_repository_is_held_until_the_owner_agrees() {
        let db = db();
        assert!(!held(&db, Some("me/app")), "never seen: nothing changes");
        assert!(!observe(&db, "me/app", false).unwrap());
        assert!(observe(&db, "Me/App", true).unwrap());
        assert!(held(&db, Some("me/app")));
        assert!(!held(&db, Some("me/other")));
        assert!(!observe(&db, "me/app", true).unwrap(), "no news");
        assert!(allow(&db, "me/app").unwrap());
        assert!(!held(&db, Some("me/app")) && allowed(&db, "me/app"));
        // Private again: the agreement was about that publicity, not the next.
        assert!(observe(&db, "me/app", false).unwrap());
        assert!(!allowed(&db, "me/app"));
        assert!(observe(&db, "me/app", true).unwrap());
        assert!(held(&db, Some("me/app")));
    }

    #[test]
    fn only_the_first_answer_is_awaited() {
        let mut answers = Answers::default();
        assert!(answers.awaited("me/app"), "GitHub was not asked yet");
        answers.asked = Some(HashSet::from(["me/app".to_string()]));
        assert!(answers.awaited("me/app"));
        assert!(!answers.awaited("me/plain"), "nobody asks about it");
        answers.seen.insert("me/app".into());
        assert!(!answers.awaited("me/app"));
    }

    use super::super::test_support::{g, gb, todo, two_installs, write, TwoInstalls};

    fn name(fx: &TwoInstalls) -> String {
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        repo.github_name.unwrap()
    }

    fn seen_public(fx: &TwoInstalls, public: bool) {
        observe(&fx.main_db, &name(fx), public).unwrap();
        observe(&fx.helper_db, &name(fx), public).unwrap();
    }

    fn remote(fx: &TwoInstalls) -> [Option<String>; 2] {
        ["dev", "helper-dev"].map(|branch| fx.remote_rev(branch))
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_public_repository_receives_nothing_until_the_owner_agrees() {
        let fx = two_installs();
        fx.make_participant();
        fx.sync_main();
        fx.sync_helper();
        seen_public(&fx, true);
        let before = remote(&fx);
        write(&fx.main_dir, "docs/todo.md", &todo(&["T-000001"]));
        write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500001"]));
        fx.sync_main();
        fx.sync_helper();
        assert_eq!(remote(&fx), before);
        // Whoever tries anyway is stopped at the transport.
        for (db, id, dir, branch) in [
            (&fx.main_db, fx.main_repo, &fx.main_dir, "dev"),
            (&fx.helper_db, fx.helper_repo, &fx.helper_dir, "helper-dev"),
        ] {
            let repo = db.get_repository(id).unwrap();
            let git = github::for_repo(&gb(), db, &repo, "whoever");
            let one = git_sync::push_branches(&git, dir, REMOTE, &[branch]).unwrap_err();
            let two = git_sync::push_refs(&git, dir, REMOTE, &[("HEAD", branch)]).unwrap_err();
            assert!(one.message.starts_with(HELD) && two.message.starts_with(HELD));
        }

        // A participant learns the decision from the owner's branch.
        allow(&fx.main_db, &name(&fx)).unwrap();
        assert!(held(&fx.helper_db, Some(&name(&fx))));
        fx.sync_main();
        let structure = fx.remote_file("dev", STRUCTURE_REL_PATH).unwrap();
        assert!(structure.contains("\"public_ok\": true"), "{structure}");
        assert_ne!(fx.remote_rev("dev"), before[0]);
        fx.sync_helper();
        assert!(!held(&fx.helper_db, Some(&name(&fx))));
        assert_ne!(fx.remote_rev("helper-dev"), before[1]);

        // Private again: the agreement leaves the published structure too.
        seen_public(&fx, false);
        fx.sync_main();
        let structure = fx.remote_file("dev", STRUCTURE_REL_PATH).unwrap();
        assert!(!structure.contains("public_ok"), "{structure}");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn a_private_again_repository_continues_without_a_decision() {
        let fx = two_installs();
        fx.make_participant();
        seen_public(&fx, true);
        write(&fx.main_dir, "docs/todo.md", &todo(&["T-000001"]));
        let before = fx.remote_rev("dev");
        fx.sync_main();
        assert_eq!(fx.remote_rev("dev"), before);
        seen_public(&fx, false);
        fx.sync_main();
        let sent = fx.remote_file("dev", "docs/todo.md").unwrap();
        assert!(sent.contains("T-000001"), "{sent}");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn switching_off_while_held_publishes_only_the_removal() {
        let fx = two_installs();
        fx.make_participant();
        fx.sync_main();
        fx.sync_helper();
        fx.catch_up_main();
        write(&fx.main_dir, "docs/private-plan.md", "secret\n");
        g(&fx.main_dir, &["add", "docs/private-plan.md"]);
        g(&fx.main_dir, &["commit", "-qm", "chore(sdh-sync): local"]);
        seen_public(&fx, true);
        let before = fx.remote_rev("dev").unwrap();

        let done = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();

        assert!(done.pushed, "{done:?}");
        assert_eq!(fx.remote_file("dev", "docs/private-plan.md"), None);
        for branch in ["dev", "helper-dev"] {
            assert_eq!(fx.remote_file(branch, STRUCTURE_REL_PATH), None, "{branch}");
        }
        let range = format!("{before}..dev");
        let changed = g(&fx.origin, &["diff", "--name-only", &before, "dev"]);
        assert_eq!(g(&fx.origin, &["rev-list", "--count", &range]).trim(), "1");
        assert!(
            changed.lines().all(|path| path.starts_with(".sdh/")),
            "{changed}"
        );
    }
}
