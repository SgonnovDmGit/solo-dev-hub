//! T-000241: the rule-proposal channel's commands — the contributor's own
//! proposals and the owner's decision machine.
//!
//! Browse an indexed snapshot, persist owner intents, and apply them after
//! validation. `sync::shared` owns transport and publication.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tauri::{AppHandle, Emitter, Manager, State};

use crate::db::AppDb;
use crate::git_ops::GitBinary;
use crate::models::{
    acceptance_pub_state, acceptance_status, decision_action, proposal_status, PendingRuleProposal,
    RuleAcceptance, RuleDecisionFile, RuleProposalFile, RuleProposalHold, RuleProposalView,
    RuleProposalsSummary,
};
use crate::sync::rule_proposals as rp;
use crate::sync::shared_structure::{self as ss, ProjectStructure};

/// An open proposal's revision changed since the caller read it.
const ERR_PROPOSAL_CHANGED: &str = "proposal_changed";
pub(crate) const AUTO_ACCEPT_ALL: &str = "rules_auto_accept_all";

fn auto_accept_enabled(global: bool, mode: &str) -> bool {
    global || mode == "auto"
}

fn git() -> Result<GitBinary, String> {
    crate::git_ops::cached_git().ok_or_else(|| "git not found".to_string())
}

fn repo_root(repo: &crate::models::Repository) -> Result<PathBuf, String> {
    repo.local_path
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .ok_or_else(|| {
            format!(
                "{}: no local checkout",
                repo.github_name.as_deref().unwrap_or("repo")
            )
        })
}

fn load_structure(root: &Path) -> Result<ProjectStructure, String> {
    let bytes = std::fs::read(root.join(ss::STRUCTURE_REL_PATH))
        .map_err(|e| format!("{}: {}", ss::STRUCTURE_REL_PATH, e))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| format!("{}: invalid JSON: {}", ss::STRUCTURE_REL_PATH, e))
}

/// The shared dev branch for reads and writes outside a sync pass. The
/// owner's structure file is the source when the worktree carries it; a
/// contributor's checkout is its own participant branch — `.sdh/project.json`
/// need not be in it — so the accepted pin in `repositories.shared_import`
/// is the fallback (it is the same branch the transport used).
fn dev_branch_for(db: &AppDb, repo_id: i64, root: &Path) -> Option<String> {
    if let Ok(s) = load_structure(root) {
        return Some(s.main.dev_branch);
    }
    ss::read_shared_import(db, repo_id).pinned_dev_branch
}

#[derive(Clone, PartialEq, Eq)]
struct ProposalScope {
    account: (String, String),
    root: PathBuf,
    repository: String,
    role: String,
    generation: u64,
}

impl ProposalScope {
    fn read(db: &AppDb, repo: &crate::models::Repository) -> Option<Self> {
        let root = PathBuf::from(repo.local_path.as_ref()?);
        let state = db.get_shared_state(repo.id).ok()?;
        let role = state.shared_role?;
        if (role == "main" && !state.shared_mode)
            || !matches!(role.as_str(), "main" | "contributor")
        {
            return None;
        }
        Some(Self {
            account: crate::sync::topology::remote_req::rule_proposal_account(db)?,
            generation: crate::sync::shared::lifecycle_generation(repo.id, &root),
            root,
            repository: repo.github_name.clone()?,
            role,
        })
    }
}

struct IndexedCatalog {
    scope: ProposalScope,
    branch: String,
    trusted: bool,
    cats: crate::sync::shared::ProposalCatalogs,
    issues: Vec<String>,
}

#[derive(Default)]
pub(crate) struct ProposalIndex {
    catalogs: Mutex<std::collections::BTreeMap<i64, Arc<IndexedCatalog>>>,
    workers: Mutex<std::collections::BTreeMap<i64, bool>>,
    refresh: Mutex<Option<bool>>,
    auto: Mutex<Option<bool>>,
}

fn indexed_catalog(db: &AppDb, repo: &crate::models::Repository) -> Option<Arc<IndexedCatalog>> {
    let scope = ProposalScope::read(db, repo)?;
    let entries = db.rule_proposal_index.catalogs.lock().ok()?;
    entries
        .get(&repo.id)
        .filter(|entry| entry.scope == scope)
        .cloned()
}

fn refresh_catalog(
    db: &AppDb,
    git: &GitBinary,
    repo: &crate::models::Repository,
) -> Option<Arc<IndexedCatalog>> {
    let scope = ProposalScope::read(db, repo)?;
    let guard = crate::sync::shared::specs_policy_guard(repo.id);
    let _hold = guard.lock().ok()?;
    let branch = dev_branch_for(db, repo.id, &scope.root)?;
    let (cats, mut issues) = catalogs_with_issues(Some(git), &scope.root, &branch, db);
    if !cats.any {
        issues.push("no dev catalog".into());
    }
    let trusted = crate::sync::shared::verified_rule_role(
        db,
        git,
        repo,
        &scope.root,
        &branch,
        cats.tips.1.as_deref(),
        &scope.role,
    )
    .is_some_and(|login| login == scope.account.0);
    if !trusted {
        issues.push("shared role not confirmed".into());
    }
    let fresh = db.get_repository(repo.id).ok()?;
    if ProposalScope::read(db, &fresh).as_ref() != Some(&scope) {
        return None;
    }
    let entry = Arc::new(IndexedCatalog {
        scope,
        branch,
        trusted,
        cats,
        issues,
    });
    db.rule_proposal_index
        .catalogs
        .lock()
        .ok()?
        .insert(repo.id, Arc::clone(&entry));
    Some(entry)
}

pub(crate) fn refresh_catalogs(db: &AppDb) {
    if let (Ok(git), Ok(repos)) = (git(), db.list_all_repos()) {
        for repo in repos {
            refresh_catalog(db, &git, &repo);
        }
    }
}

pub(crate) fn schedule_index_refresh(app: &AppHandle) {
    {
        let db = app.state::<AppDb>();
        let mut refresh = db.rule_proposal_index.refresh.lock().unwrap();
        if let Some(dirty) = refresh.as_mut() {
            *dirty = true;
            return;
        }
        *refresh = Some(false);
    }
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let db = app.state::<AppDb>();
        loop {
            refresh_catalogs(&db);
            let _ = app.emit("rule-proposals-changed", ());
            let mut refresh = db.rule_proposal_index.refresh.lock().unwrap();
            if *refresh == Some(true) {
                *refresh = Some(false);
            } else {
                *refresh = None;
                break;
            }
        }
    });
}

#[tauri::command]
pub fn refresh_rule_proposal_index(app: AppHandle) {
    schedule_index_refresh(&app);
}

pub(crate) fn schedule_rule_delivery(app: &AppHandle, repo_id: i64) {
    let db = app.state::<AppDb>();
    {
        let mut workers = db.rule_proposal_index.workers.lock().unwrap();
        if let Some(dirty) = workers.get_mut(&repo_id) {
            *dirty = true;
            return;
        }
        workers.insert(repo_id, false);
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut seconds = 2;
        loop {
            let handle = app.clone();
            let retry = tauri::async_runtime::spawn_blocking(move || {
                let db = handle.state::<AppDb>();
                let result = deliver_repo_decisions(&db, repo_id, || {
                    let _ = handle.emit("proposal-canon-applied", ());
                });
                let _ = handle.emit("rule-proposals-changed", ());
                match result {
                    Ok(retry) => retry,
                    Err(error) => {
                        eprintln!("[rule-proposals] repo {repo_id}: {error}");
                        false
                    }
                }
            })
            .await
            .unwrap_or(false);
            {
                let db = app.state::<AppDb>();
                let mut workers = db.rule_proposal_index.workers.lock().unwrap();
                if let Some(dirty) = workers.get_mut(&repo_id) {
                    if std::mem::take(dirty) {
                        seconds = 2;
                        continue;
                    }
                }
                if !retry {
                    workers.remove(&repo_id);
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
            seconds = (seconds * 2).min(60);
        }
    });
}

pub(crate) fn schedule_pending_rule_deliveries(app: &AppHandle) {
    let db = app.state::<AppDb>();
    let active = db.list_unfinished_rule_acceptances().unwrap_or_default();
    let unpublished = db.list_publishable_rule_acceptances().unwrap_or_default();
    let repos: std::collections::BTreeSet<_> = active
        .into_iter()
        .filter(|a| a.status != acceptance_status::RENDERED)
        .chain(unpublished)
        .map(|a| a.repo_id)
        .collect();
    for repo in repos {
        schedule_rule_delivery(app, repo);
    }
}

fn deliver_repo_decisions(
    db: &AppDb,
    repo_id: i64,
    on_applied: impl FnOnce(),
) -> Result<bool, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let root = repo_root(&repo)?;
    let git = git()?;
    let branch = dev_branch_for(db, repo_id, &root).ok_or("shared dev branch is not known")?;
    let result = crate::sync::shared::deliver_rule_proposals(db, &git, &repo, &root, &branch, true);
    if !refresh_catalog(db, &git, &repo)
        .is_some_and(|entry| entry.trusted && entry.scope.role == "main")
    {
        return result;
    }
    let rows = scoped_acceptances(db, repo_id)?;
    let home = dirs::home_dir().map(|h| h.join(".claude"));
    settle_applied_rule_copies(&rows, matches!(result, Ok(true)), on_applied, |a| {
        apply_decision(db, a, home.as_deref()).map(|_| ())
    })?;
    result
}

fn settle_applied_rule_copies(
    rows: &[RuleAcceptance],
    retrying_delivery: bool,
    on_applied: impl FnOnce(),
    mut render: impl FnMut(&RuleAcceptance) -> Result<(), String>,
) -> Result<(), String> {
    let mut applied = rows
        .iter()
        .filter(|a| a.status == acceptance_status::APPLIED)
        .peekable();
    if applied.peek().is_some() {
        on_applied();
    }
    // The canon is already updated. Rendering its copies can wait on any
    // checkout in the portfolio and must not stall this repo's next push.
    if !retrying_delivery {
        for row in applied {
            render(row)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Local recovery and terminal-row collection.
// ---------------------------------------------------------------------------

/// What one repo's sweep did — for tests and diagnostics; the sweep never
/// fails the list it ran before, its issues are reported alongside.
#[derive(Debug, Default, Clone, serde::Serialize)]
#[cfg(test)]
pub struct RuleProposalSweep {
    /// `pending_apply` proposal rows whose text is now canon.
    pub applied_proposals: usize,
    /// Acceptance rows that moved at least one step forward.
    pub resumed_acceptances: usize,
    /// Terminal proposal rows the GC dropped (`max_seq` survives).
    pub gc_proposals: usize,
    /// Problems the sweep hit — it retries next time.
    pub issues: Vec<String>,
}

/// The local-work sweep's contributor half — DB only: a `pending_apply`
/// row's text becomes the local canon, then the row flips `applied`.
pub(crate) fn sweep_pending_apply(db: &AppDb, repo_id: i64) -> usize {
    let _guard = crate::sync::rules_guard();
    sweep_pending_apply_locked(db, |p| p.repo_id == repo_id).unwrap_or_default()
}

pub(crate) fn complete_pending_proposals_before_reset(
    db: &AppDb,
    rule: &str,
) -> Result<(), String> {
    sweep_pending_apply_locked(db, |p| p.rule == rule).map(|_| ())
}

fn sweep_pending_apply_locked(
    db: &AppDb,
    matches: impl Fn(&crate::models::RuleProposal) -> bool,
) -> Result<usize, String> {
    let mut n = 0;
    for p in db
        .list_pending_apply_proposals()
        .map_err(|e| e.to_string())?
    {
        if !matches(&p) {
            continue;
        }
        let file = format!("skill.{}.md.tmpl", p.rule);
        db.upsert_template_file("_global", &file, &p.text, true)
            .map_err(|e| e.to_string())?;
        db.mark_rule_proposal_applied(p.repo_id, &p.file_name)
            .map_err(|e| e.to_string())?;
        n += 1;
    }
    Ok(n)
}

/// Headless fixture entry point for resuming local work without the UI.
#[cfg(test)]
pub(crate) fn sweep_acceptances(
    db: &AppDb,
    git: &GitBinary,
    root: &Path,
    repo_id: i64,
    dev_branch: &str,
    claude_dir: Option<&Path>,
) -> (usize, Vec<String>) {
    let mut resumed = 0;
    let mut issues = Vec::new();
    for a in db.list_unfinished_rule_acceptances().unwrap_or_default() {
        if a.repo_id != repo_id {
            continue;
        }
        let before = a.status.clone();
        let key = format!(
            "{}.{}.{}",
            a.rule,
            a.proposer_login,
            &a.decided_rev[..a.decided_rev.len().min(8)]
        );
        let guard = crate::sync::shared::specs_policy_guard(repo_id);
        let r = {
            let _hold = guard.lock().unwrap();
            let cats = catalogs(Some(git), root, dev_branch, db);
            advance_acceptance(db, git, root, dev_branch, &cats, &a)
        }
        .and_then(|a| apply_decision(db, &a, claude_dir));
        match r {
            Ok(a) => {
                if a.status != before {
                    resumed += 1;
                }
            }
            Err(e) => issues.push(format!("{}: {}", key, e)),
        }
    }
    (resumed, issues)
}

/// The terminal-row GC: a proposal that was withdrawn or resolved AND whose
/// origin-confirmed `remote_ver` tuple dominates the local version AND that
/// has not been touched for 30 days is dropped — the `rule_proposal_seq`
/// high-water is a separate row and survives, so a re-proposal never
/// reuses a seq the remote once saw.
pub(crate) fn gc_terminal_proposals(db: &AppDb, repo_id: i64) -> usize {
    let cutoff = chrono::Utc::now() - chrono::Duration::days(30);
    let mut n = 0;
    for p in db.list_rule_proposals(repo_id).unwrap_or_default() {
        let terminal = p.status == proposal_status::WITHDRAWN || p.resolved_action.is_some();
        if !terminal {
            continue;
        }
        let Some(rv) = p.remote_ver.as_deref() else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(rv) else {
            continue;
        };
        let rseq = v["seq"].as_i64().unwrap_or(-1);
        let rstatus = v["status"].as_str().unwrap_or("");
        // The full resolver's tuple: greater seq dominates; equal seq is
        // dominated by the terminal status or by being the same version
        // the origin already confirmed.
        let dominates = rseq > p.seq
            || (rseq == p.seq && (rstatus == proposal_status::WITHDRAWN || rstatus == p.status));
        if !dominates {
            continue;
        }
        let Ok(at) = chrono::DateTime::parse_from_rfc3339(&p.updated_at) else {
            continue;
        };
        if at > cutoff {
            continue;
        }
        if db.delete_rule_proposal(repo_id, &p.file_name).is_ok() {
            n += 1;
        }
    }
    n
}

/// Headless fixture entry point for one repository's proposal channel.
#[cfg(test)]
pub fn sweep_repo_rule_channel(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo_id: i64,
    claude_dir: Option<&Path>,
) -> RuleProposalSweep {
    let mut out = RuleProposalSweep::default();
    out.applied_proposals = sweep_pending_apply(db, repo_id);
    out.gc_proposals = gc_terminal_proposals(db, repo_id);
    let Some(git) = git else { return out };
    let Ok(repo) = db.get_repository(repo_id) else {
        return out;
    };
    let Ok(root) = repo_root(&repo) else {
        return out;
    };
    let shared = db
        .get_shared_state(repo_id)
        .map(|s| s.shared_mode && s.shared_role.as_deref() == Some("main"))
        .unwrap_or(false);
    if !shared {
        return out;
    }
    let Some(dev_branch) = dev_branch_for(db, repo_id, &root) else {
        return out;
    };
    let (n, issues) = sweep_acceptances(db, git, &root, repo_id, &dev_branch, claude_dir);
    out.resumed_acceptances = n;
    out.issues.extend(issues);
    out.issues
        .extend(crate::sync::shared::sweep_rule_publications(
            db,
            git,
            &repo,
            &root,
            &dev_branch,
        ));
    out
}

/// Local-only startup recovery. The app dispatches owner deliveries separately.
pub fn sweep_rule_channels_at_startup(db: &AppDb, report: &mut crate::models::RulesRefresh) {
    let states = match db.list_shared_states() {
        Ok(states) => states,
        Err(e) => {
            report
                .errors
                .push(crate::models::SyncIssue::lookup(crate::models::lookup::REPOS, "").detail(e));
            return;
        }
    };
    for st in states {
        sweep_pending_apply(db, st.repo_id);
        gc_terminal_proposals(db, st.repo_id);
    }
}

// ---------------------------------------------------------------------------
// Lists
// ---------------------------------------------------------------------------

/// Best-effort catalog reader for headless fixtures.
#[cfg(test)]
pub(crate) fn catalogs(
    git: Option<&GitBinary>,
    root: &Path,
    dev_branch: &str,
    db: &AppDb,
) -> crate::sync::shared::ProposalCatalogs {
    catalogs_with_issues(git, root, dev_branch, db).0
}

/// `catalogs` plus the read issues the shared reader collected. Most command
/// surfaces already have their own diagnostics channel; the auto-decider must
/// see them because a skipped artifact can hide the competing proposal that
/// makes an auto-accept unsafe.
pub(crate) fn catalogs_with_issues(
    git: Option<&GitBinary>,
    root: &Path,
    dev_branch: &str,
    db: &AppDb,
) -> (crate::sync::shared::ProposalCatalogs, Vec<String>) {
    let Some(git) = git else {
        return (crate::sync::shared::ProposalCatalogs::default(), Vec::new());
    };
    let (known, mut issues) = match crate::sync::skills::list_skill_templates(db) {
        Ok(v) => (
            v.into_iter()
                .map(|(name, _)| name)
                .collect::<std::collections::HashSet<String>>(),
            Vec::new(),
        ),
        Err(e) => (
            std::collections::HashSet::new(),
            vec![format!("skill template catalog read failed: {}", e)],
        ),
    };
    let known_fn = |r: &str| known.contains(r);
    // The last-seen origin ref is read as-is — commands do not fetch.
    let cats =
        crate::sync::shared::proposal_catalogs(git, root, dev_branch, &known_fn, &mut issues, true);
    (cats, issues)
}

/// Contributor: own proposal rows joined with what the dev tip and the
/// last-seen origin snapshot carry — `on_dev`/`on_origin` are the UI's
/// "sent / confirmed" markers.
#[cfg(test)]
pub(crate) fn list_contributor_proposals(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo: &crate::models::Repository,
) -> Result<Vec<RuleProposalView>, String> {
    let root = repo_root(repo).ok();
    let dev_branch = root.as_deref().and_then(|r| dev_branch_for(db, repo.id, r));
    let cats = match (root.as_deref(), dev_branch.as_deref()) {
        (Some(r), Some(b)) => catalogs(git, r, b, db),
        _ => Default::default(),
    };
    contributor_views(db, repo, &db.github_login().unwrap_or_default(), &cats)
}

fn contributor_views(
    db: &AppDb,
    repo: &crate::models::Repository,
    login: &str,
    cats: &crate::sync::shared::ProposalCatalogs,
) -> Result<Vec<RuleProposalView>, String> {
    let mut out = Vec::new();
    for p in db.list_rule_proposals(repo.id).map_err(|e| e.to_string())? {
        if !ss::logins_equal(&p.login, login) {
            continue;
        }
        let wire = RuleProposalFile {
            format: crate::models::PROPOSAL_FORMAT,
            login: p.login.clone(),
            rule: p.rule.clone(),
            text: p.text.clone(),
            at: p.at.clone(),
            seq: p.seq,
            status: p.status.clone(),
            base_canon_hash: p.base_canon_hash.clone(),
        };
        let canonical = rp::canonical_proposal_json(&wire);
        let matching = |map: &crate::sync::shared::ProposalMap| {
            map.get(&p.file_name)
                .filter(|(_, candidate)| rp::canonical_proposal_json(candidate) == canonical)
                .map(|(sha, _)| sha.clone())
        };
        let local = matching(&cats.local.0);
        let origin = matching(&cats.origin.0);
        let on_dev = local.is_some();
        let on_origin = origin.is_some();
        let rev = local.or(origin);
        out.push(RuleProposalView {
            file_name: p.file_name.clone(),
            rule: p.rule.clone(),
            login: p.login.clone(),
            seq: p.seq,
            status: p.status.clone(),
            text: p.text.clone(),
            at: p.at.clone(),
            rev,
            on_dev,
            on_origin,
            local_state: Some(p.local_state.clone()),
            resolved_action: p.resolved_action.clone(),
            resolved_by: p.resolved_by.clone(),
            resolved_at: p.resolved_at.clone(),
            acceptance_status: None,
            acceptance_pub_state: None,
            acceptance_action: None,
        });
    }
    Ok(out)
}

/// Owner: the proposals the dev union carries (T-000261) — an origin-only
/// proposal is listed too, each resolved against the union receipts via
/// the effective version's alias set and joined with this install's
/// acceptance row (the `queued` marker). `rev` is the deterministic CAS
/// alias the decision command accepts.
#[cfg(test)]
pub(crate) fn list_owner_proposals(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo: &crate::models::Repository,
) -> Result<Vec<RuleProposalView>, String> {
    let root = repo_root(repo)?;
    let dev_branch = dev_branch_for(db, repo.id, &root)
        .ok_or_else(|| "the shared dev branch is not known".to_string())?;
    let cats = catalogs(git, &root, &dev_branch, db);
    owner_views(db, repo.id, &cats)
}

fn owner_views(
    db: &AppDb,
    repo_id: i64,
    cats: &crate::sync::shared::ProposalCatalogs,
) -> Result<Vec<RuleProposalView>, String> {
    let acceptances = scoped_acceptances(db, repo_id)?;
    let mut out = Vec::new();
    for (file_name, u) in &cats.proposals {
        let p = &u.proposal;
        let receipt = cats.origin.1.values().find(|(_, d)| {
            ss::logins_equal(&d.login, &p.login) && u.effective_shas.contains(&d.decided_rev)
        });
        let acc = acceptances.iter().find(|a| {
            a.rule == p.rule
                && ss::logins_equal(&a.proposer_login, &p.login)
                && u.effective_shas.contains(&a.decided_rev)
        });
        let receipt =
            receipt.filter(|_| acc.is_none_or(|a| a.pub_state == acceptance_pub_state::PUBLISHED));
        out.push(RuleProposalView {
            file_name: file_name.clone(),
            rule: p.rule.clone(),
            login: p.login.clone(),
            seq: p.seq,
            status: p.status.clone(),
            text: p.text.clone(),
            at: p.at.clone(),
            // The CAS alias is deterministic — any effective sha names the
            // same canonical version.
            rev: u.effective_shas.iter().next().cloned(),
            on_dev: cats.local.0.contains_key(file_name),
            on_origin: cats.origin.0.contains_key(file_name),
            local_state: None,
            resolved_action: receipt.map(|(_, d)| d.action.clone()),
            resolved_by: receipt.map(|(_, d)| d.decided_by.clone()),
            resolved_at: receipt.map(|(_, d)| d.decided_at.clone()),
            acceptance_status: acc.map(|a| a.status.clone()),
            acceptance_pub_state: acc.map(|a| a.pub_state.clone()),
            acceptance_action: acc.map(|a| a.action.clone()),
        });
    }
    Ok(out)
}

fn scoped_acceptances(db: &AppDb, repo_id: i64) -> Result<Vec<RuleAcceptance>, String> {
    let login = db.github_login();
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let entry = indexed_catalog(db, &repo);
    let mut rows = db
        .list_rule_acceptances(repo_id)
        .map_err(|e| e.to_string())?;
    rows.retain(|a| {
        let receipt = serde_json::from_str::<RuleDecisionFile>(&a.receipt_json).ok();
        receipt
            .zip(login.as_deref())
            .is_some_and(|(r, login)| ss::logins_equal(&r.decided_by, login))
            && entry.as_ref().is_none_or(|entry| {
                db.rule_acceptance_matches_binding(
                    a,
                    &entry.scope.root.to_string_lossy(),
                    &entry.scope.repository,
                    &entry.branch,
                )
                .unwrap_or(false)
            })
    });
    Ok(rows)
}

/// Read one repository's indexed versions and current local row overlay.
#[tauri::command(async)]
pub fn list_rule_proposals(
    db: State<AppDb>,
    repo_id: i64,
) -> Result<Vec<RuleProposalView>, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    if ProposalScope::read(&db, &repo).is_none() {
        return Ok(Vec::new());
    }
    let Some(entry) = indexed_catalog(&db, &repo) else {
        return Err("proposal_index_pending".into());
    };
    let rows = if !entry.trusted {
        return Err("proposal_role_unverified".into());
    } else if entry.scope.role == "main" {
        owner_views(&db, repo_id, &entry.cats)?
    } else if entry.scope.role == "contributor" {
        contributor_views(&db, &repo, &entry.scope.account.0, &entry.cats)?
    } else {
        Vec::new()
    };
    if db
        .get_repository(repo_id)
        .ok()
        .and_then(|repo| ProposalScope::read(&db, &repo))
        .as_ref()
        != Some(&entry.scope)
    {
        return Err("proposal_index_pending".into());
    }
    Ok(rows)
}

/// Owner: decision pipeline rows, with the same read-only option as the
/// proposal list so opening a blocked notice does not retry publication.
#[tauri::command(async)]
pub fn list_rule_acceptances(
    db: State<AppDb>,
    repo_id: i64,
) -> Result<Vec<RuleAcceptance>, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let Some(entry) =
        indexed_catalog(&db, &repo).filter(|entry| entry.trusted && entry.scope.role == "main")
    else {
        return Ok(Vec::new());
    };
    let rows = scoped_acceptances(&db, repo_id)?;
    if db
        .get_repository(repo_id)
        .ok()
        .and_then(|repo| ProposalScope::read(&db, &repo))
        .as_ref()
        != Some(&entry.scope)
    {
        return Ok(Vec::new());
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Withdraw (contributor)
// ---------------------------------------------------------------------------

/// Flip the proposal to `withdrawn`; the transport uploads it on the next
/// pass. Only the proposal's owner may withdraw it.
#[tauri::command]
pub fn withdraw_rule_proposal(
    db: State<AppDb>,
    repo_id: i64,
    file_name: String,
) -> Result<(), String> {
    let p = db
        .get_rule_proposal(repo_id, &file_name)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{}: no such proposal", file_name))?;
    if p.status != proposal_status::OPEN {
        return Err(format!("{}: not open", file_name));
    }
    db.set_rule_proposal_status(repo_id, &file_name, proposal_status::WITHDRAWN)
        .map_err(|e| e.to_string())?;
    let _ = db.insert_rule_event(
        &p.rule,
        crate::db::rule_event::PROPOSAL_WITHDRAWN,
        None,
        Some(&file_name),
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// The decision machine (owner): accept / reject, strict steps per spec R4.
// ---------------------------------------------------------------------------

/// Step 0+1: find or prepare the acceptance row — against the union
/// catalog view (T-000261/D9): an origin-only proposal is decidable, and
/// `expected_rev` is the CAS — accepted when it names ANY alias of the
/// effective version, refused when it names only a stale one. Returns the
/// row to resume from — an existing one continues from its own status,
/// never re-runs the steps already done.
fn prepare_acceptance(
    db: &AppDb,
    cats: &crate::sync::shared::ProposalCatalogs,
    repo_id: i64,
    rule: &str,
    proposer_login: &str,
    expected_rev: &str,
    action: &str,
    scope: Option<&IndexedCatalog>,
) -> Result<RuleAcceptance, String> {
    let insert = |a: &RuleAcceptance| {
        if let Some(entry) = scope {
            let scope = &entry.scope;
            db.insert_scoped_rule_acceptance(
                a,
                &scope.account,
                &scope.root.to_string_lossy(),
                &scope.repository,
                &entry.branch,
            )
        } else {
            db.insert_rule_acceptance(a).map_err(|e| e.to_string())
        }
    };
    if let Some(a) = db
        .get_rule_acceptance(repo_id, rule, proposer_login, expected_rev)
        .map_err(|e| e.to_string())?
    {
        if let Some(entry) = scope {
            let current = serde_json::from_str::<RuleDecisionFile>(&a.receipt_json).ok();
            if !current.is_some_and(|r| ss::logins_equal(&r.decided_by, &entry.scope.account.0))
                || !db
                    .rule_acceptance_matches_binding(
                        &a,
                        &entry.scope.root.to_string_lossy(),
                        &entry.scope.repository,
                        &entry.branch,
                    )
                    .map_err(|e| e.to_string())?
            {
                return Err(ERR_PROPOSAL_CHANGED.into());
            }
        }
        let new_rejection =
            a.status == acceptance_status::SUPERSEDED && action == decision_action::REJECT;
        if a.action != action && !new_rejection {
            return Err(format!(
                "already decided '{}' for this revision; cannot {} it",
                a.action, action
            ));
        }
        if !new_rejection {
            return Ok(a);
        }
    }
    let pname = rp::proposal_file_name(rule, proposer_login);
    // New key — the receipt-path pre-check in the union (D8: a byte
    // conflict fails closed, it is never resolved into a row).
    let rname = rp::decision_file_name(rule, proposer_login, expected_rev);
    let rpath = format!("{}/{}", rp::RULE_DECISIONS_REL_DIR, rname);
    if let Some(shas) = cats.decisions.conflicts.get(&rname) {
        return Err(format!(
            "{}: conflicting receipts across dev refs ({}) — never resolved",
            rpath,
            shas.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    if let Some((_, d)) = cats.decisions.entries.get(&rname) {
        if d.action != action {
            return Err(format!(
                "{}: an immutable receipt holds action '{}' — never overwritten",
                rpath, d.action
            ));
        }
        // Identical receipt: create the row decided and resume at canon.
        let now = crate::db::utc_now_rfc3339();
        let a = RuleAcceptance {
            repo_id,
            rule: rule.to_string(),
            proposer_login: proposer_login.to_string(),
            decided_rev: expected_rev.to_string(),
            action: action.to_string(),
            receipt_json: serde_json::to_string(&d).unwrap_or_default(),
            proposal_text: cats
                .proposals
                .get(&pname)
                .map(|u| u.proposal.text.clone())
                .ok_or_else(|| format!("{}: proposal gone", rule))?,
            status: acceptance_status::DECIDED.to_string(),
            pub_state: acceptance_pub_state::PENDING.to_string(),
            base_canon_hash: String::new(),
            canon_hash: None,
            auto_decided: false,
            created_at: now.clone(),
            updated_at: now,
        };
        insert(&a)?;
        return Ok(a);
    }
    // Absent — snapshot the open version; a moved revision refuses.
    let u = cats
        .proposals
        .get(&pname)
        .ok_or_else(|| format!("{}: no open proposal on dev", rule))?;
    if !u.effective_shas.contains(expected_rev) {
        return Err(ERR_PROPOSAL_CHANGED.to_string());
    }
    let p = &u.proposal;
    if p.status != proposal_status::OPEN {
        return Err(ERR_PROPOSAL_CHANGED.to_string());
    }
    let canon = db
        .get_template_file("_global", &format!("skill.{}.md.tmpl", rule))
        .ok()
        .flatten()
        .map(|t| t.content)
        .unwrap_or_default();
    // Wire logins are lowercase — the proposal file names and the receipt's
    // `decided_by` follow the same grammar.
    let decided_by = scope
        .map(|s| s.scope.account.0.clone())
        .unwrap_or_else(|| db.github_login().unwrap_or_default().to_ascii_lowercase());
    let receipt = RuleDecisionFile {
        format: 1,
        action: action.to_string(),
        login: proposer_login.to_string(),
        rule: rule.to_string(),
        decided_by,
        decided_at: crate::db::utc_now_rfc3339(),
        decided_rev: expected_rev.to_string(),
        seq: p.seq,
    };
    let now = crate::db::utc_now_rfc3339();
    let a = RuleAcceptance {
        repo_id,
        rule: rule.to_string(),
        proposer_login: proposer_login.to_string(),
        decided_rev: expected_rev.to_string(),
        action: action.to_string(),
        receipt_json: serde_json::to_string(&receipt).map_err(|e| e.to_string())?,
        proposal_text: p.text.clone(),
        status: acceptance_status::PREPARED.to_string(),
        pub_state: acceptance_pub_state::PENDING.to_string(),
        base_canon_hash: rp::sha256_hex(canon.as_bytes()),
        canon_hash: None,
        auto_decided: false,
        created_at: now.clone(),
        updated_at: now,
    };
    insert(&a)?;
    Ok(a)
}

/// Validate against the live branch under the repository's policy guard.
/// Publishable rows are produced only after applying their canon.
pub(crate) fn advance_acceptance(
    db: &AppDb,
    git: &GitBinary,
    root: &Path,
    dev_branch: &str,
    cats: &crate::sync::shared::ProposalCatalogs,
    a: &RuleAcceptance,
) -> Result<RuleAcceptance, String> {
    let account = crate::sync::topology::remote_req::rule_proposal_account(db);
    let mut a = db
        .get_rule_acceptance(a.repo_id, &a.rule, &a.proposer_login, &a.decided_rev)
        .map_err(|e| e.to_string())?
        .ok_or("proposal decision no longer exists")?;
    if !matches!(
        a.status.as_str(),
        acceptance_status::PREPARED | acceptance_status::DECIDED
    ) {
        return Ok(a);
    }
    let receipt: RuleDecisionFile =
        serde_json::from_str(&a.receipt_json).map_err(|e| e.to_string())?;
    let repo = db.get_repository(a.repo_id).map_err(|e| e.to_string())?;
    if !db
        .rule_acceptance_matches_binding(
            &a,
            &root.to_string_lossy(),
            repo.github_name.as_deref().unwrap_or_default(),
            dev_branch,
        )
        .map_err(|e| e.to_string())?
    {
        return Ok(a);
    }
    if !crate::sync::shared::verified_rule_owner(
        db,
        git,
        &repo,
        root,
        dev_branch,
        cats.tips.1.as_deref(),
    )
    .is_some_and(|login| ss::logins_equal(&login, &receipt.decided_by))
    {
        return Ok(a);
    }
    let pname = rp::proposal_file_name(&a.rule, &a.proposer_login);
    let rname = rp::decision_file_name(&a.rule, &a.proposer_login, &a.decided_rev);
    let rpath = format!("{}/{}", rp::RULE_DECISIONS_REL_DIR, rname);
    if let Some(shas) = cats.decisions.conflicts.get(&rname) {
        return Err(format!(
            "{}: conflicting receipts across dev refs ({}) — never overwritten",
            rpath,
            shas.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    if let Some((sha, d)) = cats.decisions.entries.get(&rname) {
        let text = serde_json::to_string(d).map_err(|e| e.to_string())?;
        if text.trim() != a.receipt_json.trim() {
            return Err(format!(
                "{}: an immutable receipt holds other bytes ({}): never overwritten",
                rpath, sha
            ));
        }
    }
    if !cats.proposals.get(&pname).is_some_and(|u| {
        u.proposal.status == proposal_status::OPEN && u.effective_shas.contains(&a.decided_rev)
    }) {
        set_status(db, &mut a, acceptance_status::EXPIRED)?;
        return Ok(a);
    }
    if matches!(
        crate::sync::shared::dev_write_tip(git, root, dev_branch)?,
        crate::sync::shared::DevWriteTip::Blocked
    ) {
        if a.pub_state == acceptance_pub_state::BLOCKED && a.status == acceptance_status::PREPARED {
            db.set_rule_acceptance_pub_state(
                a.repo_id,
                &a.rule,
                &a.proposer_login,
                &a.decided_rev,
                acceptance_pub_state::PENDING,
            )
            .map_err(|e| e.to_string())?;
            a.pub_state = acceptance_pub_state::PENDING.into();
        }
        return Ok(a);
    }
    let _rules = crate::sync::rules_guard();
    if account != crate::sync::topology::remote_req::rule_proposal_account(db) {
        return Ok(a);
    }
    if a.status == acceptance_status::PREPARED {
        set_status(db, &mut a, acceptance_status::DECIDED)?;
    }
    if a.action == decision_action::ACCEPT {
        apply_decided_canon(db, &mut a)?;
    } else {
        complete_rejection(db, &mut a)?;
    }
    Ok(a)
}

fn complete_rejection(db: &AppDb, a: &mut RuleAcceptance) -> Result<(), String> {
    set_status(db, a, acceptance_status::RENDERED)?;
    let note = format!("receipt {}", a.decided_rev);
    let _ = db.insert_rule_event(
        &a.rule,
        crate::db::rule_event::PROPOSAL_REJECTED,
        None,
        Some(&note),
    );
    Ok(())
}

fn set_status(db: &AppDb, a: &mut RuleAcceptance, status: &str) -> Result<(), String> {
    db.set_rule_acceptance_status(
        a.repo_id,
        &a.rule,
        &a.proposer_login,
        &a.decided_rev,
        status,
        a.canon_hash.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    if a.status == acceptance_status::PREPARED
        && status == acceptance_status::DECIDED
        && a.pub_state == acceptance_pub_state::BLOCKED
    {
        a.pub_state = acceptance_pub_state::PENDING.to_owned();
    }
    if status == acceptance_status::EXPIRED && a.pub_state == acceptance_pub_state::BLOCKED {
        a.pub_state = acceptance_pub_state::OVERTAKEN.to_owned();
    }
    a.status = status.to_string();
    Ok(())
}

/// Steps 3+4 — canon + delivery (accept only). Returns the updated row.
/// A `reject` row skips both steps entirely: decided is where its content
/// work ends, and the pipeline marks it `rendered` — finished — so the
/// local-work sweep stops picking it up. The receipt's own journey lives
/// in `pub_state` and keeps publishing either way.
pub(crate) fn apply_decision(
    db: &AppDb,
    a: &RuleAcceptance,
    claude_dir: Option<&Path>,
) -> Result<RuleAcceptance, String> {
    let mut a = a.clone();
    if a.action != decision_action::ACCEPT {
        return Ok(a); // reject: no content delivery, ever.
    }
    if matches!(
        a.status.as_str(),
        s if s == acceptance_status::APPLIED || s == acceptance_status::RENDERED
            || s == acceptance_status::CONFLICTED || s == acceptance_status::SUPERSEDED
    ) {
        if a.status != acceptance_status::APPLIED {
            return Ok(a);
        }
        // applied → delivery below.
    }
    if a.status == acceptance_status::APPLIED {
        // Step 4: delivery — render-only, no collect.
        let report = crate::sync::skills::deliver_rules_only(db, claude_dir);
        if report.errors.is_empty() {
            set_status(db, &mut a, acceptance_status::RENDERED)?;
        }
        // Real I/O failure — retried by the sweep; the status stays applied.
    }
    Ok(a)
}

fn apply_decided_canon(db: &AppDb, a: &mut RuleAcceptance) -> Result<(), String> {
    let prop_hash = rp::sha256_hex(a.proposal_text.as_bytes());
    let new_status = if db.apply_auto_acceptance(a).map_err(|e| e.to_string())? {
        acceptance_status::APPLIED
    } else {
        acceptance_status::CONFLICTED
    };
    a.status = new_status.to_string();
    a.canon_hash = Some(prop_hash);
    let note = format!("receipt {}", a.decided_rev);
    if new_status == acceptance_status::APPLIED {
        let _ = db.insert_rule_event(
            &a.rule,
            crate::db::rule_event::PROPOSAL_ACCEPTED,
            None,
            Some(&note),
        );
    }
    Ok(())
}

/// The decision machine's body, shared by the command and the tests:
/// `(repo_id, rule, proposer_login, expected_rev, action)` — `expected_rev`
/// is the blob sha of the open proposal version the caller saw, the CAS of
/// the decision.
#[cfg(test)]
pub(crate) fn decide(
    db: &AppDb,
    repo_id: i64,
    rule: &str,
    proposer_login: &str,
    expected_rev: &str,
    action: &str,
) -> Result<RuleAcceptance, String> {
    decide_in(
        db,
        repo_id,
        rule,
        proposer_login,
        expected_rev,
        action,
        None,
    )
}

#[cfg(test)]
fn decide_in(
    db: &AppDb,
    repo_id: i64,
    rule: &str,
    proposer_login: &str,
    expected_rev: &str,
    action: &str,
    claude_dir: Option<&Path>,
) -> Result<RuleAcceptance, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let root = repo_root(&repo)?;
    let git = git()?;
    let dev_branch = dev_branch_for(db, repo_id, &root)
        .ok_or_else(|| "the shared dev branch is not known".to_string())?;
    // T-000261/D9: the union over BOTH dev refs — a proposal that only the
    // fetched origin tip carries is decidable without a local `dev` ref.
    let cats = catalogs(Some(&git), &root, &dev_branch, db);
    if !cats.any {
        return Err(format!("{}: no dev catalog", dev_branch));
    }
    let a = prepare_acceptance(
        db,
        &cats,
        repo_id,
        rule,
        proposer_login,
        expected_rev,
        action,
        None,
    )?;
    let a = {
        let guard = crate::sync::shared::specs_policy_guard(repo_id);
        let _hold = guard.lock().unwrap();
        let cats = catalogs(Some(&git), &root, &dev_branch, db);
        advance_acceptance(db, &git, &root, &dev_branch, &cats, &a)?
    };
    if matches!(
        a.status.as_str(),
        acceptance_status::APPLIED | acceptance_status::RENDERED
    ) {
        let issues =
            crate::sync::shared::sweep_rule_publications(db, &git, &repo, &root, &dev_branch);
        if !issues.is_empty() {
            return Err(issues.join("; "));
        }
    }
    apply_decision(db, &a, claude_dir)
}

// ---------------------------------------------------------------------------
// T-000264: the post-pass auto-decider (spec D4)
// ---------------------------------------------------------------------------

/// What one auto-decide sweep did. `accepted` counts the proposals the
/// machine accepted; `held` the ones a conflict verdict held back (the
/// attention surface reads the live state, so they need no detail here);
/// errors never abort the sweep — one bad repo cannot silence the rest.
pub(crate) struct AutoDecideOutcome {
    pub accepted: u32,
    pub held: u32,
    pub errors: Vec<String>,
}

pub(crate) struct AutoCandidate {
    pub repo_id: i64,
    pub rule: String,
    pub login: String,
    pub text: String,
    pub base_canon_hash: Option<String>,
    pub rev: String,
    seq: i64,
    /// The repo's mode — the machine decides only auto ones, but a manual
    /// repo's open proposals still COMPETE: they target the same canon on
    /// this install, and silently picking one side of a disagreement is the
    /// exact mistake the conflict verdict exists to prevent (spec D4 scans
    /// the portfolio, not the auto subset).
    pub auto: bool,
}

/// The machine half of `rule_proposals_mode = 'auto'` — runs AFTER the
/// sync pass, when no `specs_policy_guard` is held anywhere up the call
/// stack (the mutex is not recursive; `decide` takes it per receipt).
///
/// The sweep, in spec order:
/// 1. SCAN FIRST, decide nothing yet: every unresolved open proposal of
///    every shared repo this install is the main of — across the whole
///    portfolio, so the traversal order never becomes the policy.
/// 2. Per candidate the pure verdict (S3): baseless stays manual,
///    competing texts stay manual, a moved canon stays manual.
/// 3. `Clean` candidates go through the very same `decide` machine the
///    owner's click would — same CAS, same receipt, same canon write.
///
/// "Unresolved": no union receipt closes the effective version AND no
/// acceptance row exists for it. The second half is what keeps a manual
/// `reject` from being re-decided into an `accept` error every pass —
/// and a stuck accept needs no help from here, because the transport's
/// `publish_pending_receipts` already resumes those inside the pass.
/// The portfolio-wide scan shared by the decider and the chip's summary:
/// every unresolved open proposal of every repo this install is the main
/// of. "Unresolved": no union receipt closes the effective version AND no
/// acceptance row exists for it. Both callers must see the same set —
/// a chip counting what the machine would not look at (or the reverse)
/// is a lie in either direction.
pub(crate) struct OpenScan {
    pub candidates: Vec<AutoCandidate>,
    catalogs: std::collections::BTreeMap<i64, CatalogRevision>,
    /// Every reason the portfolio scan could not see the whole truth. The
    /// auto-decider treats any entry here as a hard stop: an unreadable repo
    /// can hide the competing proposal that makes an accept unsafe.
    pub scan_errors: Vec<String>,
}

struct CatalogRevision {
    root: PathBuf,
    dev: String,
    generation: u64,
    mode: String,
    global_auto: bool,
    account: (String, String),
    repository: String,
    tips: (Option<String>, Option<String>),
}

pub(crate) fn scan_open_candidates(db: &AppDb) -> OpenScan {
    collect_open_candidates(db, true)
}

fn collect_open_candidates(db: &AppDb, refresh: bool) -> OpenScan {
    let mut out = OpenScan {
        candidates: Vec::new(),
        catalogs: Default::default(),
        scan_errors: Vec::new(),
    };
    let mut git = None;
    let global_auto = match db.get_setting(AUTO_ACCEPT_ALL) {
        Ok(value) => value.as_deref() == Some("1"),
        Err(e) => {
            out.scan_errors.push(format!("proposal policy: {e}"));
            return out;
        }
    };
    let repos = match db.list_all_repos() {
        Ok(repos) => repos,
        Err(e) => {
            out.scan_errors
                .push(format!("repositories: list read failed: {}", e));
            return out;
        }
    };
    for repo in &repos {
        let label = repo
            .github_name
            .clone()
            .unwrap_or_else(|| format!("repo {}", repo.id));
        let state = match db.get_shared_state(repo.id) {
            Ok(state) => state,
            Err(e) => {
                out.scan_errors
                    .push(format!("{}: shared-state read failed: {}", label, e));
                continue;
            }
        };
        if state.shared_role.as_deref() != Some("main") {
            continue;
        }
        let auto = auto_accept_enabled(global_auto, &state.rule_proposals_mode);
        let entry = if refresh {
            git.get_or_insert_with(crate::git_ops::cached_git)
                .as_ref()
                .and_then(|git| refresh_catalog(db, git, repo))
        } else {
            indexed_catalog(db, repo)
        };
        let Some(entry) = entry else {
            if refresh {
                let reason = repo_root(repo)
                    .err()
                    .unwrap_or_else(|| format!("{label}: proposal catalog unavailable"));
                out.scan_errors.push(reason);
            }
            continue;
        };
        for issue in &entry.issues {
            out.scan_errors
                .push(format!("{label}: catalog read: {issue}"));
        }
        if !entry.trusted {
            if refresh && entry.issues.is_empty() {
                out.scan_errors
                    .push(format!("{label}: shared owner not confirmed"));
            }
            continue;
        }
        let cats = &entry.cats;
        out.catalogs.insert(
            repo.id,
            CatalogRevision {
                generation: entry.scope.generation,
                root: entry.scope.root.clone(),
                dev: entry.branch.clone(),
                mode: state.rule_proposals_mode,
                global_auto,
                account: entry.scope.account.clone(),
                repository: entry.scope.repository.clone(),
                tips: cats.tips.clone(),
            },
        );
        let acceptances = match scoped_acceptances(db, repo.id) {
            Ok(acceptances) => acceptances,
            Err(e) => {
                // Scanning with an empty acceptance list is safe only because
                // the error above stops every auto decision; keeping the
                // candidates preserves the owner's summary instead of hiding
                // the visible part of the portfolio too.
                out.scan_errors
                    .push(format!("{}: acceptances read failed: {}", label, e));
                Vec::new()
            }
        };
        for (_, u) in &cats.proposals {
            let p = &u.proposal;
            if p.status != crate::models::proposal_status::OPEN {
                continue;
            }
            let receipted = cats.decisions.entries.values().any(|(_, d)| {
                ss::logins_equal(&d.login, &p.login) && u.effective_shas.contains(&d.decided_rev)
            });
            if receipted {
                continue;
            }
            let queued = acceptances.iter().any(|a| {
                a.rule == p.rule
                    && a.status != acceptance_status::EXPIRED
                    && ss::logins_equal(&a.proposer_login, &p.login)
                    && u.effective_shas.contains(&a.decided_rev)
            });
            if queued {
                continue;
            }
            let Some(rev) = u.effective_shas.iter().next().cloned() else {
                continue;
            };
            out.candidates.push(AutoCandidate {
                repo_id: repo.id,
                rule: p.rule.clone(),
                login: p.login.clone(),
                text: p.text.clone(),
                base_canon_hash: p.base_canon_hash.clone(),
                rev,
                seq: p.seq,
                auto,
            });
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn auto_decide_rule_proposals(
    db: &AppDb,
    claude_dir: Option<&Path>,
) -> AutoDecideOutcome {
    let mut out = prepare_automatic_decisions(db);
    resume_auto_intents(db, claude_dir, &mut out);
    out
}

pub(crate) fn schedule_auto_decisions(app: &AppHandle) {
    {
        let db = app.state::<AppDb>();
        let mut scheduled = db.rule_proposal_index.auto.lock().unwrap();
        if let Some(dirty) = scheduled.as_mut() {
            *dirty = true;
            return;
        }
        *scheduled = Some(false);
    }
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let db = app.state::<AppDb>();
        loop {
            let out = prepare_automatic_decisions(&db);
            for issue in out.errors {
                eprintln!("[rule-proposals] auto policy: {issue}");
            }
            if out.accepted > 0 {
                schedule_pending_rule_deliveries(&app);
            }
            let _ = app.emit("rule-proposals-changed", ());
            let mut scheduled = db.rule_proposal_index.auto.lock().unwrap();
            if *scheduled == Some(true) {
                *scheduled = Some(false);
            } else {
                *scheduled = None;
                break;
            }
        }
    });
}

fn prepare_automatic_decisions(db: &AppDb) -> AutoDecideOutcome {
    static SWEEP: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _sweep = SWEEP.lock().unwrap();
    let mut out = AutoDecideOutcome {
        accepted: 0,
        held: 0,
        errors: Vec::new(),
    };
    // Prepared intents are not open candidates, even after a failed receipt.
    // Step 1 — the scan (shared with the chip's summary command). Steps
    // 2+3 — verdicts, then decisions. The competition set of a rule is
    // the texts of ALL its unresolved candidates portfolio-wide: same
    // text from two repos is one intent, distinct texts are the conflict.
    let scan = scan_open_candidates(db);
    if !scan.scan_errors.is_empty() {
        // Fail closed: one unreadable repo can hide a competitor for any
        // rule, because all repos target the same global canon on this
        // install. With the scan incomplete there is no safe subset to
        // decide — not even proposals in perfectly readable repos.
        out.errors.extend(scan.scan_errors);
        return out;
    }
    let mut groups = std::collections::BTreeMap::<&str, Vec<&AutoCandidate>>::new();
    for c in &scan.candidates {
        groups.entry(&c.rule).or_default().push(c);
    }
    for (rule, group) in groups {
        match prepare_auto_group(db, rule, &group, &scan.catalogs) {
            Ok((prepared, held)) => {
                out.accepted += prepared;
                out.held += held;
            }
            Err(e) => out.errors.push(format!("{rule}: {e}")),
        }
    }
    if out.accepted > 0 || out.held > 0 {
        eprintln!(
            "[rule-proposals] auto-decide: {} accepted, {} held, {} errors",
            out.accepted,
            out.held,
            out.errors.len()
        );
    }
    out
}

#[cfg(test)]
fn resume_auto_intents(db: &AppDb, claude_dir: Option<&Path>, out: &mut AutoDecideOutcome) {
    let pending = match db.list_unfinished_rule_acceptances() {
        Ok(rows) => rows,
        Err(e) => {
            out.errors.push(e.to_string());
            return;
        }
    };
    let ids: std::collections::BTreeSet<_> = pending
        .into_iter()
        .filter(|a| a.status != acceptance_status::RENDERED)
        .map(|a| a.repo_id)
        .collect();
    for id in ids {
        let run = || -> Result<(), String> {
            let repo = db.get_repository(id).map_err(|e| e.to_string())?;
            let root = repo_root(&repo)?;
            let git = git()?;
            let branch = dev_branch_for(db, id, &root).ok_or("shared dev branch is not known")?;
            crate::sync::shared::deliver_rule_proposals(db, &git, &repo, &root, &branch, false)?;
            for row in scoped_acceptances(db, id)? {
                if row.status == acceptance_status::APPLIED {
                    apply_decision(db, &row, claude_dir)?;
                }
            }
            refresh_catalog(db, &git, &repo);
            Ok(())
        };
        if let Err(error) = run() {
            out.errors.push(format!("repo {id}: {error}"));
        }
    }
}

fn prepare_auto_group(
    db: &AppDb,
    rule: &str,
    group: &[&AutoCandidate],
    catalogs: &std::collections::BTreeMap<i64, CatalogRevision>,
) -> Result<(u32, u32), String> {
    let texts: Vec<_> = group.iter().map(|c| c.text.as_str()).collect();
    let Some(canon) = db
        .get_template_file("_global", &format!("skill.{rule}.md.tmpl"))
        .map_err(|e| e.to_string())?
    else {
        return Ok((0, group.iter().filter(|c| c.auto).count() as u32));
    };
    let base = rp::sha256_hex(canon.content.as_bytes());
    let mut held = 0;
    let eligible: Vec<_> = group
        .iter()
        .copied()
        .filter(|c| c.auto)
        .filter(|c| {
            let clean = rp::auto_verdict(c.base_canon_hash.as_deref(), &base, &texts)
                == rp::AutoVerdict::Clean;
            held += u32::from(!clean);
            clean
        })
        .collect();
    if eligible.is_empty() {
        return Ok((0, held));
    }
    let git = git()?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let account = catalogs
        .values()
        .next()
        .ok_or("owner catalog unavailable")?
        .account
        .clone();
    let decided_by = account.0.clone();
    let mut intents = Vec::new();
    let tips = |root: &Path, dev: &str| -> Result<_, String> {
        Ok((
            crate::git_sync::rev_parse(&git, root, &format!("refs/heads/{dev}"))?,
            crate::git_sync::rev_parse(&git, root, &format!("refs/remotes/origin/{dev}"))?,
        ))
    };
    for c in eligible {
        let receipt = RuleDecisionFile {
            format: 1,
            action: decision_action::ACCEPT.to_string(),
            login: c.login.clone(),
            rule: c.rule.clone(),
            decided_by: decided_by.clone(),
            decided_at: now.clone(),
            decided_rev: c.rev.clone(),
            seq: c.seq,
        };
        intents.push(RuleAcceptance {
            repo_id: c.repo_id,
            rule: c.rule.clone(),
            proposer_login: c.login.clone(),
            decided_rev: c.rev.clone(),
            action: receipt.action.clone(),
            receipt_json: serde_json::to_string(&receipt).map_err(|e| e.to_string())?,
            proposal_text: c.text.clone(),
            status: acceptance_status::PREPARED.into(),
            pub_state: acceptance_pub_state::PENDING.into(),
            base_canon_hash: base.clone(),
            canon_hash: None,
            auto_decided: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        });
    }
    // Repo guards are ordered by id. No rule rendering or receipt delivery
    // runs under them; this short preparation takes no rules guard.
    let guards: Vec<_> = catalogs
        .keys()
        .map(|&id| crate::sync::shared::specs_policy_guard(id))
        .collect();
    let Ok(_holds) = guards
        .iter()
        .map(|g| g.try_lock())
        .collect::<Result<Vec<_>, _>>()
    else {
        return Ok((0, held));
    };
    let owners: Vec<_> = catalogs
        .iter()
        .map(|(&id, c)| (id, c.root.to_string_lossy().into_owned(), c.mode.clone()))
        .collect();
    let policy = catalogs.values().next().map(|c| (c.global_auto, &account));
    let bindings: Vec<_> = catalogs
        .iter()
        .map(|(&id, c)| {
            (
                id,
                c.root.to_string_lossy().into_owned(),
                c.repository.clone(),
                c.dev.clone(),
            )
        })
        .collect();
    let prepared =
        db.prepare_auto_acceptances(&intents, Some(&owners), policy, &bindings, || {
            for (&id, catalog) in catalogs {
                let repo = db.get_repository(id).map_err(|e| e.to_string())?;
                let root = repo_root(&repo)?;
                if root != catalog.root
                    || crate::sync::shared::lifecycle_generation(id, &root) != catalog.generation
                    || catalog.account != account
                    || dev_branch_for(db, id, &root).as_deref() != Some(catalog.dev.as_str())
                    || tips(&root, &catalog.dev)? != catalog.tips
                {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
    if !prepared {
        return Err("canonical text or proposal revision changed after scan".into());
    }
    Ok((intents.len() as u32, held))
}

#[tauri::command(async)]
pub fn rule_proposals_summary(db: State<AppDb>) -> Result<RuleProposalsSummary, String> {
    let account = crate::sync::topology::remote_req::rule_proposal_account(&db);
    let mut scan = collect_open_candidates(&db, false);
    let mut owners = std::mem::take(&mut scan.catalogs);
    let mut summary = summarize_proposals(&db, scan);
    owners.retain(|&id, catalog| {
        db.get_repository(id)
            .ok()
            .and_then(|repo| ProposalScope::read(&db, &repo))
            .is_some_and(|scope| {
                scope.role == "main"
                    && scope.account == catalog.account
                    && scope.generation == catalog.generation
                    && scope.root == catalog.root
                    && scope.repository == catalog.repository
            })
    });
    summary.pending.retain(|p| owners.contains_key(&p.repo_id));
    summary.decisions.retain(|d| {
        let Some(owner) = owners.get(&d.repo_id) else {
            return false;
        };
        let Ok(Some(a)) = db.get_rule_acceptance(d.repo_id, &d.rule, &d.login, &d.rev) else {
            return false;
        };
        serde_json::from_str::<RuleDecisionFile>(&a.receipt_json)
            .is_ok_and(|r| ss::logins_equal(&r.decided_by, &owner.account.0))
            && db
                .rule_acceptance_matches_binding(
                    &a,
                    &owner.root.to_string_lossy(),
                    &owner.repository,
                    &owner.dev,
                )
                .unwrap_or(false)
    });
    if account != crate::sync::topology::remote_req::rule_proposal_account(&db) {
        return Ok(RuleProposalsSummary::default());
    }
    Ok(summary)
}

fn summarize_proposals(db: &AppDb, scan: OpenScan) -> RuleProposalsSummary {
    let mut summary = RuleProposalsSummary {
        scan_errors: scan.scan_errors,
        ..Default::default()
    };
    let mut groups = std::collections::BTreeMap::<&str, Vec<&AutoCandidate>>::new();
    for candidate in &scan.candidates {
        groups.entry(&candidate.rule).or_default().push(candidate);
    }
    for (rule, group) in groups {
        let texts: Vec<_> = group.iter().map(|c| c.text.as_str()).collect();
        let canon_hash = group.iter().any(|c| c.auto).then(|| {
            db.get_template_file("_global", &format!("skill.{rule}.md.tmpl"))
                .map(|template| template.map(|t| rp::sha256_hex(t.content.as_bytes())))
        });
        if let Some(Err(err)) = &canon_hash {
            summary
                .scan_errors
                .push(format!("{rule}: canon read failed: {err}"));
        }
        for c in group {
            let held_reason = if c.auto {
                let Some(Ok(hash)) = &canon_hash else {
                    continue;
                };
                Some(match hash {
                    None => RuleProposalHold::NoCanon,
                    Some(hash) => {
                        match rp::auto_verdict(c.base_canon_hash.as_deref(), hash, &texts) {
                            rp::AutoVerdict::Clean => continue,
                            rp::AutoVerdict::NoProvableBase => RuleProposalHold::NoProvableBase,
                            rp::AutoVerdict::CompetingProposals => {
                                RuleProposalHold::CompetingProposals
                            }
                            rp::AutoVerdict::CanonDiverged => RuleProposalHold::CanonDiverged,
                        }
                    }
                })
            } else {
                None
            };
            summary.pending.push(PendingRuleProposal {
                repo_id: c.repo_id,
                rule: c.rule.clone(),
                login: c.login.clone(),
                rev: c.rev.clone(),
                held_reason,
            });
        }
    }
    match db.rule_proposal_decision_notices() {
        Ok(notices) => summary.decisions = notices,
        Err(err) => summary
            .scan_errors
            .push(format!("decisions: read failed: {err}")),
    }
    summary
}

/// The owner decision command.
#[tauri::command(async)]
pub fn decide_rule_proposal(
    app: AppHandle,
    db: State<AppDb>,
    repo_id: i64,
    rule: String,
    proposer_login: String,
    expected_rev: String,
    action: String,
) -> Result<RuleAcceptance, String> {
    let a = queue_rule_decision(&db, repo_id, &rule, &proposer_login, &expected_rev, &action)?;
    schedule_rule_delivery(&app, repo_id);
    Ok(a)
}

pub(crate) fn queue_rule_decision(
    db: &AppDb,
    repo_id: i64,
    rule: &str,
    proposer_login: &str,
    expected_rev: &str,
    action: &str,
) -> Result<RuleAcceptance, String> {
    if action != decision_action::ACCEPT && action != decision_action::REJECT {
        return Err(format!("action must be accept|reject, got {}", action));
    }
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let entry = indexed_catalog(db, &repo)
        .filter(|entry| entry.trusted && entry.scope.role == "main" && entry.issues.is_empty())
        .ok_or_else(|| ERR_PROPOSAL_CHANGED.to_string())?;
    prepare_acceptance(
        db,
        &entry.cats,
        repo_id,
        rule,
        proposer_login,
        expected_rev,
        action,
        Some(&entry),
    )
}

/// Resolve only the conflict the owner saw. A later edit to the canon
/// reopens the conflict rather than silently overriding that edit.
#[tauri::command(async)]
pub fn resolve_rule_acceptance_conflict(
    app: AppHandle,
    db: State<AppDb>,
    repo_id: i64,
    rule: String,
    proposer_login: String,
    decided_rev: String,
    resolution: String,
) -> Result<RuleAcceptance, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let entry = indexed_catalog(&db, &repo)
        .filter(|entry| entry.trusted && entry.scope.role == "main")
        .ok_or_else(|| ERR_PROPOSAL_CHANGED.to_string())?;
    let mut a = db
        .get_rule_acceptance(repo_id, &rule, &proposer_login, &decided_rev)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{}.{}: no such acceptance", rule, proposer_login))?;
    let receipt: RuleDecisionFile =
        serde_json::from_str(&a.receipt_json).map_err(|e| e.to_string())?;
    if !ss::logins_equal(&entry.scope.account.0, &receipt.decided_by)
        || !db
            .rule_acceptance_matches_binding(
                &a,
                &entry.scope.root.to_string_lossy(),
                &entry.scope.repository,
                &entry.branch,
            )
            .map_err(|e| e.to_string())?
    {
        return Err(ERR_PROPOSAL_CHANGED.into());
    }
    if a.status != acceptance_status::CONFLICTED {
        return Err(format!(
            "{}.{}: not conflicted (status {})",
            rule, proposer_login, a.status
        ));
    }
    match resolution.as_str() {
        "apply" => {
            let canon = db
                .get_template_file("_global", &format!("skill.{}.md.tmpl", a.rule))
                .map_err(|e| e.to_string())?
                .ok_or("rule no longer exists")?;
            let hash = rp::sha256_hex(canon.content.as_bytes());
            db.retry_rule_acceptance_with_base(&a, &hash, &entry.scope.account)?;
            a.status = acceptance_status::PREPARED.into();
            a.base_canon_hash = hash;
            schedule_rule_delivery(&app, repo_id);
            Ok(a)
        }
        "dismiss" => {
            set_status(&db, &mut a, acceptance_status::SUPERSEDED)?;
            Ok(a)
        }
        other => Err(format!("resolution must be apply|dismiss, got {}", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::RuleProposal;

    fn db() -> AppDb {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        db.upsert_template_file("_global", "skill.sdh-alpha.md.tmpl", "CANON", false)
            .unwrap();
        db
    }

    fn acceptance(status: &str, pub_state: &str, action: &str, rev: &str) -> RuleAcceptance {
        RuleAcceptance {
            repo_id: 1,
            rule: "sdh-alpha".into(),
            proposer_login: "helper".into(),
            decided_rev: rev.into(),
            action: action.into(),
            receipt_json: "{}".into(),
            proposal_text: "PROPOSED".into(),
            status: status.into(),
            pub_state: pub_state.into(),
            base_canon_hash: rp::sha256_hex(b"CANON"),
            canon_hash: None,
            auto_decided: false,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn proposal(status: &str, resolved: Option<&str>, remote_ver: Option<&str>) -> RuleProposal {
        RuleProposal {
            repo_id: 1,
            file_name: "sdh-alpha.helper.json".into(),
            login: "helper".into(),
            rule: "sdh-alpha".into(),
            seq: 3,
            status: status.into(),
            local_state: "applied".into(),
            text: "T".into(),
            at: "2026-11-08T00:00:00Z".into(),
            resolved_action: resolved.map(str::to_string),
            resolved_by: None,
            resolved_at: None,
            resolved_rev: None,
            remote_ver: remote_ver.map(str::to_string),
            base_canon_hash: None,
            updated_at: String::new(),
        }
    }

    #[test]
    fn applied_canon_notifies_without_rendering_while_publication_needs_another_pass() {
        let applied = acceptance(
            acceptance_status::APPLIED,
            acceptance_pub_state::PENDING,
            decision_action::ACCEPT,
            "applied",
        );
        let mut notified = false;
        settle_applied_rule_copies(
            std::slice::from_ref(&applied),
            true,
            || notified = true,
            |_| panic!("a publication retry must not wait for the portfolio render"),
        )
        .unwrap();
        assert!(notified);

        let mut rendered = false;
        settle_applied_rule_copies(
            &[applied],
            false,
            || {},
            |row| {
                assert_eq!(row.decided_rev, "applied");
                rendered = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(rendered);
    }

    #[test]
    fn proposal_badge_indexes_exact_pending_versions_and_explains_holds() {
        let db = db();
        let base = rp::sha256_hex(b"CANON");
        let candidate =
            |repo_id, rule: &str, rev: &str, text: &str, auto, hash: Option<&str>| AutoCandidate {
                repo_id,
                rule: rule.into(),
                login: "helper".into(),
                text: text.into(),
                base_canon_hash: hash.map(str::to_owned),
                rev: rev.into(),
                seq: 1,
                auto,
            };
        let scan = |candidates| OpenScan {
            candidates,
            catalogs: Default::default(),
            scan_errors: Vec::new(),
        };
        let ready = summarize_proposals(
            &db,
            scan(vec![candidate(
                1,
                "sdh-alpha",
                "clean",
                "A",
                true,
                Some(&base),
            )]),
        );
        assert!(ready.pending.is_empty());
        assert!(ready.decisions.is_empty());
        assert!(ready.scan_errors.is_empty());

        let mixed = summarize_proposals(
            &db,
            scan(vec![
                candidate(1, "sdh-alpha", "competing", "A", true, Some(&base)),
                candidate(2, "sdh-alpha", "manual", "B", false, Some(&base)),
                candidate(3, "sdh-alpha", "legacy", "A", true, None),
                candidate(4, "sdh-no-canon", "missing", "A", true, Some(&base)),
            ]),
        );
        let labels: Vec<_> = mixed
            .pending
            .iter()
            .map(|p| (p.repo_id, p.rev.as_str(), p.held_reason.as_ref()))
            .collect();
        assert_eq!(
            labels,
            [
                (1, "competing", Some(&RuleProposalHold::CompetingProposals)),
                (2, "manual", None),
                (3, "legacy", Some(&RuleProposalHold::NoProvableBase)),
                (4, "missing", Some(&RuleProposalHold::NoCanon)),
            ]
        );
        let diverged = summarize_proposals(
            &db,
            scan(vec![candidate(
                1,
                "sdh-alpha",
                "moved",
                "A",
                true,
                Some("old"),
            )]),
        );
        assert_eq!(
            diverged.pending[0].held_reason,
            Some(RuleProposalHold::CanonDiverged)
        );
    }

    #[test]
    fn proposal_badge_distinguishes_empty_portfolio_scan_failure_and_db_read_failure() {
        let db = db();
        let empty = summarize_proposals(&db, scan_open_candidates(&db));
        assert!(
            empty.pending.is_empty() && empty.decisions.is_empty() && empty.scan_errors.is_empty()
        );

        db.set_shared_role(1, Some("main")).unwrap();
        let missing_checkout = summarize_proposals(&db, scan_open_candidates(&db));
        assert!(missing_checkout.pending.is_empty() && missing_checkout.decisions.is_empty());
        assert!(missing_checkout
            .scan_errors
            .iter()
            .any(|e| e.contains("Owner/api: no local checkout")));

        db.conn
            .lock()
            .unwrap()
            .execute("DROP TABLE rule_acceptances", [])
            .unwrap();
        let unreadable = summarize_proposals(&db, scan_open_candidates(&db));
        assert!(unreadable
            .scan_errors
            .iter()
            .any(|e| e.contains("decisions: read failed")));
    }

    // The fail-closed scan regression lives in `db::rule_proposals::tests` so
    // the release's focused `db::rule_proposals` filter exercises it.

    #[test]
    fn the_gc_drops_only_old_terminal_rows_whose_remote_dominates() {
        let db = db();
        let file = "sdh-alpha.helper.json";
        // Withdrawn + dominating remote + old → dropped; seq survives.
        db.upsert_rule_proposal(&proposal(
            proposal_status::WITHDRAWN,
            None,
            Some("{\"seq\":3,\"status\":\"withdrawn\",\"sha\":\"x\"}"),
        ))
        .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE rule_proposals SET updated_at = '2026-09-01T00:00:00Z' WHERE repo_id = 1",
                [],
            )
            .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO rule_proposal_seq (repo_id, file_name, max_seq) VALUES (1, ?1, 7)",
                [file],
            )
            .unwrap();
        assert_eq!(gc_terminal_proposals(&db, 1), 1);
        assert!(db.get_rule_proposal(1, file).unwrap().is_none());
        assert_eq!(db.rule_proposal_max_seq(1, file).unwrap(), 7);

        // Fresh terminal row → kept (under 30 days).
        db.upsert_rule_proposal(&proposal(
            proposal_status::WITHDRAWN,
            None,
            Some("{\"seq\":3,\"status\":\"withdrawn\",\"sha\":\"x\"}"),
        ))
        .unwrap();
        assert_eq!(gc_terminal_proposals(&db, 1), 0);
        // Older remote (seq below the row's) → kept.
        db.set_rule_proposal_remote_ver(
            1,
            file,
            Some("{\"seq\":2,\"status\":\"open\",\"sha\":\"y\"}"),
        )
        .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE rule_proposals SET updated_at = '2026-09-01T00:00:00Z' WHERE repo_id = 1",
                [],
            )
            .unwrap();
        assert_eq!(gc_terminal_proposals(&db, 1), 0);
        // An open row is never terminal.
        db.upsert_rule_proposal(&proposal(proposal_status::OPEN, None, None))
            .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE rule_proposals SET updated_at = '2026-09-01T00:00:00Z' WHERE repo_id = 1",
                [],
            )
            .unwrap();
        assert_eq!(gc_terminal_proposals(&db, 1), 0);
        // A resolved row whose remote confirmed the version → dropped.
        db.upsert_rule_proposal(&proposal(
            proposal_status::OPEN,
            Some("reject"),
            Some("{\"seq\":3,\"status\":\"open\",\"sha\":\"x\"}"),
        ))
        .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE rule_proposals SET updated_at = '2026-09-01T00:00:00Z' WHERE repo_id = 1",
                [],
            )
            .unwrap();
        assert_eq!(gc_terminal_proposals(&db, 1), 1);
    }

    #[test]
    fn the_sweep_applies_pending_proposals_to_the_canon() {
        let db = db();
        let mut p = proposal(proposal_status::OPEN, None, None);
        p.local_state = crate::models::proposal_local_state::PENDING_APPLY.to_string();
        p.text = "NEW CANON".into();
        db.upsert_rule_proposal(&p).unwrap();
        assert_eq!(sweep_pending_apply(&db, 1), 1);
        let canon = db
            .get_template_file("_global", "skill.sdh-alpha.md.tmpl")
            .unwrap()
            .unwrap();
        assert_eq!(canon.content, "NEW CANON");
        assert_eq!(
            db.get_rule_proposal(1, "sdh-alpha.helper.json")
                .unwrap()
                .unwrap()
                .local_state,
            "applied"
        );
        // Idempotent: nothing left to do.
        assert_eq!(sweep_pending_apply(&db, 1), 0);
    }

    #[test]
    fn a_rejected_decision_finishes_rendered_and_never_touches_the_canon() {
        let db = db();
        let rev = "a".repeat(40);
        db.insert_rule_acceptance(&acceptance(
            acceptance_status::DECIDED,
            acceptance_pub_state::PENDING,
            decision_action::REJECT,
            &rev,
        ))
        .unwrap();
        let mut a = db
            .get_rule_acceptance(1, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        complete_rejection(&db, &mut a).unwrap();
        assert_eq!(a.status, acceptance_status::RENDERED);
        assert_eq!(a.pub_state, acceptance_pub_state::PENDING);
        let canon = db
            .get_template_file("_global", "skill.sdh-alpha.md.tmpl")
            .unwrap()
            .unwrap();
        assert_eq!(canon.content, "CANON");
        // The rejection is in the history once.
        let events = db.list_rule_events("sdh-alpha").unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == crate::db::rule_event::PROPOSAL_REJECTED)
                .count(),
            1
        );
    }

    #[test]
    fn a_conflicted_acceptance_only_moves_on_an_explicit_action() {
        let db = db();
        let rev = "b".repeat(40);
        // The canon diverged after the decision → conflicted is stable.
        db.upsert_template_file("_global", "skill.sdh-alpha.md.tmpl", "DIVERGED", true)
            .unwrap();
        db.insert_rule_acceptance(&acceptance(
            acceptance_status::DECIDED,
            acceptance_pub_state::PENDING,
            decision_action::ACCEPT,
            &rev,
        ))
        .unwrap();
        let mut a = db
            .get_rule_acceptance(1, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        apply_decided_canon(&db, &mut a).unwrap();
        assert_eq!(a.status, acceptance_status::CONFLICTED);
        assert_eq!(a.pub_state, acceptance_pub_state::PENDING);
        // The diverged canon is left alone until the owner chooses.
        assert_eq!(
            db.get_template_file("_global", "skill.sdh-alpha.md.tmpl")
                .unwrap()
                .unwrap()
                .content,
            "DIVERGED"
        );
    }

    #[test]
    fn resuming_manual_acceptance_checks_canon_after_the_reset_lock_is_released() {
        let db = db();
        let rev = "c".repeat(40);
        let choice = acceptance(
            acceptance_status::DECIDED,
            acceptance_pub_state::PENDING,
            decision_action::ACCEPT,
            &rev,
        );
        db.insert_rule_acceptance(&choice).unwrap();
        let (entered, waiting) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let reset = crate::sync::rules_guard();
            let task = scope.spawn(|| {
                entered.send(()).unwrap();
                let _guard = crate::sync::rules_guard();
                let mut choice = choice;
                apply_decided_canon(&db, &mut choice).unwrap();
                choice
            });
            waiting.recv().unwrap();
            db.upsert_template_file("_global", "skill.sdh-alpha.md.tmpl", "BUNDLED", false)
                .unwrap();
            drop(reset);
            let result = task.join().unwrap();
            assert_eq!(result.status, acceptance_status::CONFLICTED);
            assert_eq!(result.pub_state, acceptance_pub_state::PENDING);
        });
        assert_eq!(
            db.get_template_file("_global", "skill.sdh-alpha.md.tmpl")
                .unwrap()
                .unwrap()
                .content,
            "BUNDLED"
        );
    }

    #[test]
    fn dismiss_leaves_the_application_and_does_not_publish_acceptance() {
        let db = db();
        let rev = "c".repeat(40);
        db.insert_rule_acceptance(&acceptance(
            acceptance_status::CONFLICTED,
            acceptance_pub_state::PENDING,
            decision_action::ACCEPT,
            &rev,
        ))
        .unwrap();
        let a = db
            .get_rule_acceptance(1, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        assert_eq!(a.status, acceptance_status::CONFLICTED);
        // `dismiss` → superseded; pub_state untouched.
        db.set_rule_acceptance_status(
            1,
            "sdh-alpha",
            "helper",
            &rev,
            acceptance_status::SUPERSEDED,
            None,
        )
        .unwrap();
        let a = db
            .get_rule_acceptance(1, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        assert_eq!(a.status, acceptance_status::SUPERSEDED);
        assert_eq!(a.pub_state, acceptance_pub_state::PENDING);
        assert!(!db
            .list_publishable_rule_acceptances()
            .unwrap()
            .iter()
            .any(|x| x.decided_rev == rev));
    }
}
