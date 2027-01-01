//! T-000358: the owner moves a participant to another branch or removes them.
//! Both are one commit to the project structure on the owner's branch; the
//! other installations follow it like any other change of the structure.
use super::*;
use crate::models::{MemberBranch, MemberOptions};
use ss::MemberChange;

/// The first version that keeps the numbers and the edits of a removed
/// participant. An older one would give both away again.
const FORMER_MIN_VERSION: &str = "1.26.11";

/// The fetched project the owner is looking at.
struct Owned {
    repo: Repository,
    root: PathBuf,
    git: GitBinary,
    me: String,
    tip: String,
    marker: String,
    structure: ProjectStructure,
}

/// Caller holds the repository guard.
fn fetched(db: &AppDb, git: &GitBinary, repo_id: i64) -> Result<Owned, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if !state.shared_mode {
        return Err("only the owner of a shared repo can change its participants".into());
    }
    let root = repo_root(&repo)?;
    let me = db
        .github_login()
        .ok_or("the GitHub login of this install is unknown")?;
    let git = git_sync::github::for_repo(git, db, &repo, &me);
    let github = repo
        .github_name
        .as_deref()
        .ok_or("no bound GitHub repository")?;
    maintenance::verify_bound_origin(&git, &root, github)?;
    net_slot(NetKind::Fetch, repo_id, &root, Duration::ZERO);
    fetch_noted(&git, repo_id, &root).map_err(|e| e.to_string())?;
    let dev = own_branch_of(db, repo_id).ok_or("no eligible owner branch")?;
    let tip = git_sync::rev_parse(&git, &root, &remote_ref(&dev))?.ok_or("no fetched owner ref")?;
    let structure = fetched_activation_owner(db, &git, &repo, &root, &tip)?;
    if !same_branch(&structure.main.dev_branch, &dev) {
        return Err("the owner's branch has changed".into());
    }
    let marker = protocol_blob(&git, &root, &tip)?
        .ok_or("the project has not published its chronology yet")?;
    Ok(Owned {
        repo,
        root,
        git,
        me,
        tip,
        marker,
        structure,
    })
}

impl Owned {
    /// A participant's branch has to carry the project's chronology and say
    /// which version they run, or it would stop everybody's exchange.
    fn ready(&self, branch: &str, login: &str) -> Result<bool, String> {
        let Some(tip) = git_sync::rev_parse(&self.git, &self.root, &remote_ref(branch))? else {
            return Ok(false);
        };
        if protocol_blob(&self.git, &self.root, &tip)?.as_ref() != Some(&self.marker) {
            return Ok(false);
        }
        let minimum = maintenance::minimum_for_marker(&self.git, &self.root, &self.marker)?;
        let version = history_version(&self.git, &self.root, &tip, login)?;
        Ok(version.is_some_and(|version| version_gte(&version, minimum)))
    }

    fn free_branches(&self, login: &str) -> Result<Vec<String>, String> {
        let prefix = format!("refs/remotes/{REMOTE}/");
        let refs = git_bytes(
            &self.git,
            &self.root,
            &["for-each-ref", "--format=%(refname)", &prefix],
            &[],
        )?;
        let names = String::from_utf8_lossy(&refs).into_owned();
        let taken = |name: &str| {
            let others = self.structure.participants.iter();
            let others = others.filter(|p| !ss::logins_equal(&p.login, login));
            ["master", "main", "HEAD"]
                .iter()
                .any(|fixed| name.eq_ignore_ascii_case(fixed))
                || same_branch(name, &self.structure.main.dev_branch)
                || others.into_iter().any(|p| same_branch(name, &p.branch))
        };
        Ok(names
            .lines()
            .filter_map(|name| name.strip_prefix(&prefix))
            .filter(|name| ss::is_valid_branch_name(name) && !taken(name))
            .map(str::to_owned)
            .collect())
    }

    /// Who would lose track of a removed participant.
    fn outdated(&self, login: &str) -> Result<Vec<String>, String> {
        let mut outdated = Vec::new();
        for p in &self.structure.participants {
            let tip = git_sync::rev_parse(&self.git, &self.root, &remote_ref(&p.branch))?;
            let Some(tip) = tip.filter(|_| !ss::logins_equal(&p.login, login)) else {
                continue;
            };
            let version = history_version(&self.git, &self.root, &tip, &p.login)?;
            if !version.is_some_and(|v| version_gte(&v, FORMER_MIN_VERSION)) {
                outdated.push(p.login.clone());
            }
        }
        Ok(outdated)
    }

    /// Commits by people that are only in this participant's branch.
    fn unmerged(&self, branch: &str) -> Result<usize, String> {
        let Some(tip) = git_sync::rev_parse(&self.git, &self.root, &remote_ref(branch))? else {
            return Ok(0);
        };
        let range = format!("{}..{tip}", self.tip);
        let args = ["log", "--no-merges", "--format=%ae", &range];
        let authors = git_bytes(&self.git, &self.root, &args, &[])?;
        let authors = String::from_utf8_lossy(&authors).into_owned();
        Ok(authors.lines().filter(|a| *a != SDH_COMMIT_EMAIL).count())
    }
}

/// What the owner can choose for `login`, by the branches GitHub has now.
pub fn member_options(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    login: &str,
) -> Result<MemberOptions, String> {
    let guard = specs_policy_guard(repo_id);
    let _hold = guard.lock().unwrap();
    let owned = fetched(db, git, repo_id)?;
    let member = owned
        .structure
        .participants
        .iter()
        .find(|p| ss::logins_equal(&p.login, login))
        .ok_or_else(|| format!("{login} is not a participant of this project"))?;
    let mut branches = Vec::new();
    for name in owned.free_branches(login)? {
        if !same_branch(&name, &member.branch) {
            let ready = owned.ready(&name, login)?;
            branches.push(MemberBranch { name, ready });
        }
    }
    Ok(MemberOptions {
        branches,
        outdated: owned.outdated(login)?,
        unmerged: owned.unmerged(&member.branch)?,
    })
}

/// `branch`: the new branch of the participant; none removes them.
pub fn change_member(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    login: &str,
    branch: Option<&str>,
) -> Result<ProjectStructure, String> {
    let guard = specs_policy_guard(repo_id);
    let _hold = guard.lock().unwrap();
    let owned = fetched(db, git, repo_id)?;
    let change = match branch {
        Some(branch) => {
            if !owned.ready(branch, login)? {
                return Err(format!(
                    "{branch}: merge {} into it first",
                    owned.structure.main.dev_branch
                ));
            }
            MemberChange::Branch(branch.to_owned())
        }
        None => {
            let outdated = owned.outdated(login)?;
            if !outdated.is_empty() {
                let outdated = outdated.join(", ");
                return Err(format!(
                    "{outdated}: need Solo Dev Hub {FORMER_MIN_VERSION} or later"
                ));
            }
            MemberChange::Remove
        }
    };
    let next = ss::change_member(&owned.structure, login, &change)?;
    let plan = [maintenance::bytes(
        STRUCTURE_REL_PATH,
        ss::serialize_structure(&next),
    )];
    maintenance::publish(
        &owned.git,
        &owned.root,
        &owned.me,
        &next.main.dev_branch,
        &owned.tip,
        &plan,
    )?;
    bump_lifecycle_generation(owned.repo.id, &owned.root);
    Ok(next)
}

/// This install's participant follows the branch the owner has given them: the
/// setting is taken over only when it still names the previous one. Returns
/// whether it has changed.
pub(super) fn follow_assigned_branch(
    db: &AppDb,
    repo_id: i64,
    structure: &ProjectStructure,
    login: &str,
) -> Result<bool, String> {
    let mut members = structure.participants.iter();
    let Some(me) = members.find(|p| ss::logins_equal(&p.login, login)) else {
        return Ok(false);
    };
    let mut import = ss::read_shared_import_strict(db, repo_id)?;
    let previous = import.enrolled_branch.replace(me.branch.clone());
    if previous.as_ref() == Some(&me.branch) {
        return Ok(false);
    }
    let own = own_branch_of(db, repo_id);
    let follows = previous.is_some() && own == previous;
    if follows {
        db.set_autocommit_branch(repo_id, Some(&me.branch))
            .map_err(|e| e.to_string())?;
    }
    ss::write_shared_import(db, repo_id, &import)?;
    Ok(follows)
}
