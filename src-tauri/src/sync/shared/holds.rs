//! T-000362: why letters of a repository are not moving. Every step that skips
//! it says so here; the first success takes the reason back. In memory only:
//! after a restart the next pass finds out again.
use super::inoutbox::Snapshot;
use super::*;
use crate::models::ExchangeHold;

/// What a reason is about: a repository can have one of each.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum About {
    /// The published branches could not be read or proved.
    Branches,
    /// Letters wait for the checkout.
    Checkout,
    /// A participant is missing; the others work on.
    Member,
}

type Held = BTreeMap<(i64, About), (ExchangeHold, Instant)>;
static HELD: Mutex<Held> = Mutex::new(BTreeMap::new());

fn hold(code: &str, params: Vec<String>) -> ExchangeHold {
    ExchangeHold {
        repo_id: 0,
        repo: String::new(),
        code: code.into(),
        params,
        held_secs: 0,
    }
}

/// `None` takes the reason back. One that only changes its numbers keeps its
/// age.
pub(super) fn set(id: i64, about: About, reason: Option<ExchangeHold>) {
    let mut held = HELD.lock().unwrap();
    let Some(reason) = reason else {
        held.remove(&(id, about));
        return;
    };
    let since = match held.get(&(id, about)) {
        Some((old, since)) if old.code == reason.code => *since,
        _ => Instant::now(),
    };
    held.insert((id, about), (reason, since));
}

/// The reasons that stand in the way of `id`, oldest kinds first.
pub(crate) fn of(db: &AppDb, id: i64) -> Vec<ExchangeHold> {
    let Ok(repo) = db.get_repository(id) else {
        return Vec::new();
    };
    let held = HELD.lock().unwrap();
    let mine = held.iter().filter(|((repo, _), _)| *repo == id);
    mine.map(|(_, (reason, since))| ExchangeHold {
        repo_id: id,
        repo: repo.display_name(),
        held_secs: since.elapsed().as_secs(),
        ..reason.clone()
    })
    .collect()
}

/// The reason behind a failed reading of the published branches.
pub(super) fn unreadable(error: &str) -> ExchangeHold {
    let words = |text: &str| -> Vec<String> { text.split(' ').map(str::to_owned).collect() };
    if let Some((_, progress)) = error.split_once(edit_history::REPLAY_PENDING) {
        // "… checked 200 of 2152 commits"
        if let [read, _, all, ..] = words(progress.trim()).as_slice() {
            return hold("reading", vec![read.clone(), all.clone()]);
        }
    }
    // "… login on origin/branch: 1.25.0 (need >= 1.26.0)"
    if let Some((before, need)) = error.split_once(" (need >= ") {
        let login = before.split_once(" on origin/").map(|(login, _)| login);
        let login = login.and_then(|text| text.rsplit([' ', ':']).next());
        if let Some(login) = login.filter(|login| !login.is_empty()) {
            let need = need.trim_end_matches(')');
            return hold("outdated", vec![login.to_owned(), need.to_owned()]);
        }
    }
    hold("other", vec![error.to_owned()])
}

/// Why the checkout does not take letters although its branches are fine.
pub(super) fn checkout(git: &GitBinary, root: &Path, source: &Snapshot) -> Option<ExchangeHold> {
    if source.writable(git, root) {
        return None;
    }
    let needed = source.writer_branch()?;
    let current = current_branch(git, root).ok().flatten().unwrap_or_default();
    if &current != needed {
        return Some(hold("branch", vec![current, needed.clone()]));
    }
    let count = |range: String| {
        let out = git_sync::run_ok(git, root, &["rev-list", "--count", &range]).ok()?;
        let count = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (count != "0").then_some(count)
    };
    let tip = source.tips.get(needed)?;
    if let Some(ahead) = count(format!("{tip}..HEAD")) {
        return Some(hold("unpushed", vec![ahead, needed.clone()]));
    }
    if let Some(behind) = count(format!("HEAD..{tip}")) {
        return Some(hold("behind", vec![behind, needed.clone()]));
    }
    Some(hold("operation", Vec::new()))
}

/// Participants whose branch is gone from GitHub: a warning, nobody waits.
pub(super) fn missing(
    structure: &ProjectStructure,
    tips: &BTreeMap<String, String>,
) -> Option<ExchangeHold> {
    let mut gone = structure.participants.iter();
    let gone = gone.find(|p| !tips.contains_key(&p.branch))?;
    Some(hold(
        "missing",
        vec![gone.branch.clone(), gone.login.clone()],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_keeps_its_age_until_it_changes_or_goes() {
        let db = AppDb::new(":memory:".into()).unwrap();
        let repo = db
            .upsert_repository("owner/held", None, None, None, None, None)
            .unwrap();
        let id = db.bump_repo_id(repo.id);
        let codes = || of(&db, id).into_iter().map(|h| h.code).collect::<Vec<_>>();
        assert!(codes().is_empty());
        set(id, About::Checkout, Some(hold("behind", vec!["1".into()])));
        HELD.lock()
            .unwrap()
            .get_mut(&(id, About::Checkout))
            .unwrap()
            .1 -= Duration::from_secs(60);
        set(id, About::Checkout, Some(hold("behind", vec!["2".into()])));
        let held = of(&db, id);
        assert!(held[0].held_secs >= 60 && held[0].params == ["2"]);
        assert_eq!(held[0].repo, "held");
        set(id, About::Checkout, Some(hold("branch", Vec::new())));
        assert_eq!(of(&db, id)[0].held_secs, 0, "another reason starts anew");
        set(id, About::Member, Some(hold("missing", Vec::new())));
        assert_eq!(codes(), ["branch", "missing"]);
        set(id, About::Checkout, None);
        assert_eq!(codes(), ["missing"]);
        set(id, About::Member, None);
    }

    #[test]
    fn reasons_are_read_from_what_the_check_says() {
        let reading = format!(
            "docs/todo.md: {} 200 of 2152 commits",
            edit_history::REPLAY_PENDING
        );
        assert_eq!(unreadable(&reading).code, "reading");
        assert_eq!(unreadable(&reading).params, ["200", "2152"]);
        let old = chronology_wait("helper on origin/helper/dev: 1.25.0 (need >= 1.26.0)");
        assert_eq!(unreadable(&old).code, "outdated");
        assert_eq!(unreadable(&old).params, ["helper", "1.26.0"]);
        assert_eq!(unreadable("something else").params, ["something else"]);
    }
}
