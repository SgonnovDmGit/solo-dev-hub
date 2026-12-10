//! T-000241: the rule-proposal channel's commands — the contributor's own
//! proposals and the owner's decision machine.
//!
//! The transport itself lives in `sync::shared::sync_rule_proposals` (Phase
//! A); what is here is the local work: listing both sides, withdrawing a
//! proposal, and the strict-stepped decision machine (`accept`/`reject`)
//! that writes the immutable receipt and then applies the proposed text to
//! the owner's canon.

use std::path::{Path, PathBuf};

use tauri::State;

use crate::db::AppDb;
use crate::git_ops::{commit_paths, current_branch, GitBinary};
use crate::git_sync::{self, FileChange, FileContent};
use crate::models::{
    acceptance_pub_state, acceptance_status, decision_action, proposal_status, PendingRuleProposal,
    RuleAcceptance, RuleDecisionFile, RuleProposalFile, RuleProposalHold, RuleProposalView,
    RuleProposalsSummary,
};
use crate::sync::rule_proposals as rp;
use crate::sync::shared_structure::{self as ss, ProjectStructure};

/// An open proposal's revision changed since the caller read it.
const ERR_PROPOSAL_CHANGED: &str = "proposal_changed";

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

// ---------------------------------------------------------------------------
// The sweeps (startup + list): resume unfinished local work, retry
// publications, GC terminal proposal rows.
// ---------------------------------------------------------------------------

/// What one repo's sweep did — for tests and diagnostics; the sweep never
/// fails the list it ran before, its issues are reported alongside.
#[derive(Debug, Default, Clone, serde::Serialize)]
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

/// The local-work sweep's owner half: every unfinished acceptance resumes
/// at its first incomplete step — `prepared` → the receipt step, `decided`
/// → canon + delivery, `applied` → delivery, `rendered` → nothing left.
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
        let r = (|| -> Result<RuleAcceptance, String> {
            let a = if a.status == acceptance_status::PREPARED {
                publish_receipt(db, git, root, repo_id, dev_branch, &a)?
            } else {
                a
            };
            apply_decision(db, &a, claude_dir)
        })();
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

/// Run every sweep for one repo: the local-work resume (pending proposals
/// for any role, unfinished acceptances for the owner), the publication
/// retry (owner) and the terminal-row GC. Called at startup for every
/// shared repo and before the list commands answer — the state the UI sees
/// is the freshest the machine could reach.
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

/// The startup sweep: every repo that takes part in shared mode in any
/// way — its unfinished work resumes, its owed receipts retry.
pub fn sweep_rule_channels_at_startup(db: &AppDb, report: &mut crate::models::RulesRefresh) {
    let Some(git) = crate::git_ops::cached_git() else {
        return;
    };
    let claude = dirs::home_dir().map(|h| h.join(".claude"));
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
        let r = sweep_repo_rule_channel(db, Some(&git), st.repo_id, claude.as_deref());
        for i in r.issues {
            report.errors.push(
                crate::models::SyncIssue::new(
                    crate::models::SyncIssueCode::RuleFailed,
                    format!("repo {}", st.repo_id),
                )
                .target(".sdh/rule-decisions/")
                .detail(i),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Lists
// ---------------------------------------------------------------------------

/// The blob sha this install's wire form of `p` hashes to — the same
/// digest `commit_files_to_branch` gives the uploaded bytes, so it is the
/// `rev` the dev tip will name once the upload lands.
pub(crate) fn local_rev(git: &GitBinary, root: &Path, p: &RuleProposalFile) -> Option<String> {
    let rel = format!(
        "{}/{}",
        rp::RULE_PROPOSALS_REL_DIR,
        rp::proposal_file_name(&p.rule, &p.login)
    );
    git_sync::hash_object_write(
        git,
        root,
        Path::new(&rel),
        rp::canonical_proposal_json(p).as_bytes(),
    )
    .ok()
}

/// Both dev refs' catalogs plus their union — best-effort (a missing dev
/// branch reads as empty maps). T-000261/D9: the union view is what every
/// reader and the decision machine resolve against; the per-ref maps stay
/// for the `on_dev`/`on_origin` markers and origin-only confirmations.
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
    let mut out = Vec::new();
    for p in db.list_rule_proposals(repo.id).map_err(|e| e.to_string())? {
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
        let rev = match (git, root.as_deref()) {
            (Some(g), Some(r)) => local_rev(g, r, &wire),
            _ => None,
        };
        let on_dev = rev.as_deref().is_some_and(|sha| {
            cats.local
                .0
                .get(&p.file_name)
                .is_some_and(|(s, _)| s == sha)
        });
        let on_origin = rev.as_deref().is_some_and(|sha| {
            cats.origin
                .0
                .get(&p.file_name)
                .is_some_and(|(s, _)| s == sha)
        });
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
pub(crate) fn list_owner_proposals(
    db: &AppDb,
    git: Option<&GitBinary>,
    repo: &crate::models::Repository,
) -> Result<Vec<RuleProposalView>, String> {
    let root = repo_root(repo)?;
    let dev_branch = dev_branch_for(db, repo.id, &root)
        .ok_or_else(|| "the shared dev branch is not known".to_string())?;
    let cats = catalogs(git, &root, &dev_branch, db);
    let acceptances = db.list_rule_acceptances(repo.id).unwrap_or_default();
    let mut out = Vec::new();
    for (file_name, u) in &cats.proposals {
        let p = &u.proposal;
        let receipt = cats.decisions.entries.values().find(|(_, d)| {
            ss::logins_equal(&d.login, &p.login) && u.effective_shas.contains(&d.decided_rev)
        });
        let acc = acceptances.iter().find(|a| {
            a.rule == p.rule
                && ss::logins_equal(&a.proposer_login, &p.login)
                && u.effective_shas.contains(&a.decided_rev)
        });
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

/// The proposals of one shared repo — read from the owner's dev union or
/// from the contributor's own rows. Normal pane reads run sweeps first;
/// badge drill-down observes the states as indexed, without resuming work.
#[tauri::command(async)]
pub fn list_rule_proposals(
    db: State<AppDb>,
    repo_id: i64,
    read_only: Option<bool>,
) -> Result<Vec<RuleProposalView>, String> {
    let git = crate::git_ops::cached_git();
    if !read_only.unwrap_or(false) {
        let claude = dirs::home_dir().map(|h| h.join(".claude"));
        sweep_repo_rule_channel(&db, git.as_ref(), repo_id, claude.as_deref());
    }
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if state.shared_mode && state.shared_role.as_deref() == Some("main") {
        return list_owner_proposals(&db, git.as_ref(), &repo);
    }
    list_contributor_proposals(&db, git.as_ref(), &repo)
}

/// Owner: decision pipeline rows, with the same read-only option as the
/// proposal list so opening a blocked notice does not retry publication.
#[tauri::command(async)]
pub fn list_rule_acceptances(
    db: State<AppDb>,
    repo_id: i64,
    read_only: Option<bool>,
) -> Result<Vec<RuleAcceptance>, String> {
    if !read_only.unwrap_or(false) {
        let git = crate::git_ops::cached_git();
        let claude = dirs::home_dir().map(|h| h.join(".claude"));
        sweep_repo_rule_channel(&db, git.as_ref(), repo_id, claude.as_deref());
    }
    db.list_rule_acceptances(repo_id).map_err(|e| e.to_string())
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
pub(crate) fn prepare_acceptance(
    db: &AppDb,
    cats: &crate::sync::shared::ProposalCatalogs,
    repo_id: i64,
    rule: &str,
    proposer_login: &str,
    expected_rev: &str,
    action: &str,
) -> Result<RuleAcceptance, String> {
    if let Some(a) = db
        .get_rule_acceptance(repo_id, rule, proposer_login, expected_rev)
        .map_err(|e| e.to_string())?
    {
        if a.action != action {
            return Err(format!(
                "already decided '{}' for this revision; cannot {} it",
                a.action, action
            ));
        }
        return Ok(a);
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
        db.insert_rule_acceptance(&a).map_err(|e| e.to_string())?;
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
    let decided_by = db.github_login().unwrap_or_default().to_ascii_lowercase();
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
    db.insert_rule_acceptance(&a).map_err(|e| e.to_string())?;
    Ok(a)
}

/// Step 2 — RECEIPT inside the repo's policy guard (the per-repo git
/// critical section): identical → decided; conflicting → error, never
/// overwritten; absent → revalidate the open revision, commit the receipt.
/// T-000261/D9: the checks read the union (a receipt only origin knows is
/// seen), and the write honours the ancestry gate — a stale or diverged
/// local dev is never forked; a missing one is created at
/// `origin + the receipt`.
pub(crate) fn publish_receipt(
    db: &AppDb,
    git: &GitBinary,
    root: &Path,
    repo_id: i64,
    dev_branch: &str,
    a: &RuleAcceptance,
) -> Result<RuleAcceptance, String> {
    let _guard = crate::sync::shared::specs_policy_guard(repo_id);
    let _hold = _guard.lock().unwrap();
    let cats = catalogs(Some(git), root, dev_branch, db);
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
        if text.trim() == a.receipt_json.trim() {
            // Identical already there — a crash between commit and the
            // status write resumes here.
            let mut a = a.clone();
            set_status(db, &mut a, acceptance_status::DECIDED)?;
            return Ok(a);
        }
        return Err(format!(
            "{}: an immutable receipt holds other bytes ({}): never overwritten",
            rpath, sha
        ));
    }
    // Absent — the open revision must still be what was decided on: the
    // decided_rev names the effective version (any alias), not a stale one.
    let u = cats
        .proposals
        .get(&pname)
        .ok_or_else(|| format!("{}: proposal gone", a.rule))?;
    if !u.effective_shas.contains(&a.decided_rev) {
        let mut a = a.clone();
        set_status(db, &mut a, acceptance_status::EXPIRED)?;
        return Ok(a);
    }
    // Commit the receipt to dev — under the D9 ancestry gate.
    let change = FileChange {
        rel_path: PathBuf::from(&rpath),
        content: Some(FileContent::Bytes(a.receipt_json.clone().into_bytes())),
    };
    let subject = "chore(sdh-sync): rule decisions";
    let body = format!(
        "Rule proposal decision written by Solo Dev Hub.\n\nSDH-Participant: {}",
        db.github_login().unwrap_or_default()
    );
    match crate::sync::shared::dev_write_tip(git, root, dev_branch)? {
        crate::sync::shared::DevWriteTip::Blocked => {
            return Err(format!(
                "shared_blocked: local {} lacks the fetched origin tip — the receipt retries after the merge",
                dev_branch
            ));
        }
        crate::sync::shared::DevWriteTip::CreateAtOrigin(origin_tip) => {
            git_sync::refuse_checked_out(git, root, dev_branch, "the receipt retries later")
                .map_err(|e| format!("shared_blocked: {}", e))?;
            if !crate::sync::shared::create_dev_at_origin(
                git,
                root,
                dev_branch,
                &origin_tip,
                &[change],
                &format!("{}\n\n{}", subject, body),
                crate::sync::autocommit::SDH_COMMIT_NAME,
                crate::sync::autocommit::SDH_COMMIT_EMAIL,
            )
            .map_err(|e| e.to_string())?
            {
                // The ref appeared concurrently or the tree was equal —
                // either way the receipt did not land; retry next pass.
                return Err("shared_blocked: dev moved; the receipt retries later".to_string());
            }
        }
        crate::sync::shared::DevWriteTip::Local => {
            if current_branch(git, root)
                .ok()
                .flatten()
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(dev_branch))
            {
                let full = root.join(&rpath);
                if let Some(parent) = full.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                std::fs::write(&full, &a.receipt_json).map_err(|e| e.to_string())?;
                commit_paths(
                    git,
                    root,
                    dev_branch,
                    &[PathBuf::from(&rpath)],
                    subject,
                    Some(&body),
                    crate::sync::autocommit::SDH_COMMIT_NAME,
                    crate::sync::autocommit::SDH_COMMIT_EMAIL,
                )
                .map_err(|e| e.to_string())?;
            } else {
                git_sync::refuse_checked_out(git, root, dev_branch, "the receipt retries later")
                    .map_err(|e| format!("shared_blocked: {}", e))?;
                git_sync::commit_files_to_branch(
                    git,
                    root,
                    dev_branch,
                    &[change],
                    &format!("{}\n\n{}", subject, body),
                    crate::sync::autocommit::SDH_COMMIT_NAME,
                    crate::sync::autocommit::SDH_COMMIT_EMAIL,
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }
    let mut a = a.clone();
    set_status(db, &mut a, acceptance_status::DECIDED)?;
    Ok(a)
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
        if a.status == acceptance_status::DECIDED {
            set_status(db, &mut a, acceptance_status::RENDERED)?;
            let note = format!("receipt {}", a.decided_rev);
            let _ = db.insert_rule_event(
                &a.rule,
                crate::db::rule_event::PROPOSAL_REJECTED,
                None,
                Some(&note),
            );
        }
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
    if a.status == acceptance_status::DECIDED {
        let _guard = crate::sync::rules_guard();
        // Startup may have read this row before a more recent decision or
        // reset. Read the decision again under the same lock as the canon.
        if let Some(current) = db
            .get_rule_acceptance(a.repo_id, &a.rule, &a.proposer_login, &a.decided_rev)
            .map_err(|e| e.to_string())?
        {
            a = current;
        }
        if a.status == acceptance_status::DECIDED {
            apply_decided_canon(db, &mut a)?;
        }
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
    let file_name = format!("skill.{}.md.tmpl", a.rule);
    let current = db
        .get_template_file("_global", &file_name)
        .map_err(|e| e.to_string())?
        .map(|t| t.content)
        .unwrap_or_default();
    let cur_hash = rp::sha256_hex(current.as_bytes());
    let prop_hash = rp::sha256_hex(a.proposal_text.as_bytes());
    let new_status = if a.auto_decided {
        if db.apply_auto_acceptance(a).map_err(|e| e.to_string())? {
            acceptance_status::APPLIED
        } else {
            acceptance_status::CONFLICTED
        }
    } else {
        let status = if cur_hash == a.base_canon_hash || cur_hash == prop_hash {
            acceptance_status::APPLIED
        } else {
            acceptance_status::CONFLICTED
        };
        if status == acceptance_status::APPLIED && cur_hash != prop_hash {
            db.upsert_template_file("_global", &file_name, &a.proposal_text, true)
                .map_err(|e| e.to_string())?;
        }
        db.set_rule_acceptance_status(
            a.repo_id,
            &a.rule,
            &a.proposer_login,
            &a.decided_rev,
            status,
            Some(&prop_hash),
        )
        .map_err(|e| e.to_string())?;
        status
    };
    a.status = new_status.to_string();
    a.canon_hash = Some(prop_hash);
    let note = format!("receipt {}", a.decided_rev);
    let _ = db.insert_rule_event(
        &a.rule,
        crate::db::rule_event::PROPOSAL_ACCEPTED,
        None,
        Some(&note),
    );
    Ok(())
}

/// The decision machine's body, shared by the command and the tests:
/// `(repo_id, rule, proposer_login, expected_rev, action)` — `expected_rev`
/// is the blob sha of the open proposal version the caller saw, the CAS of
/// the decision.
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
        dirs::home_dir().as_deref(),
    )
}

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
    )?;
    let a = if a.status == acceptance_status::PREPARED {
        publish_receipt(db, &git, &root, repo_id, &dev_branch, &a)?
    } else {
        a
    };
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
    tips: (Option<String>, Option<String>),
}

pub(crate) fn scan_open_candidates(db: &AppDb) -> OpenScan {
    let mut out = OpenScan {
        candidates: Vec::new(),
        catalogs: Default::default(),
        scan_errors: Vec::new(),
    };
    let mut git = None;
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
        let auto = state.rule_proposals_mode == "auto";
        let root = match repo_root(repo) {
            Ok(root) => root,
            Err(e) => {
                out.scan_errors.push(e);
                continue;
            }
        };
        let Some(git) = git.get_or_insert_with(crate::git_ops::cached_git).as_ref() else {
            out.scan_errors
                .push(format!("{}: git not available", label));
            continue;
        };
        let Some(dev_branch) = dev_branch_for(db, repo.id, &root) else {
            out.scan_errors
                .push(format!("{}: shared dev branch unknown", label));
            continue;
        };
        let (cats, catalog_issues) = catalogs_with_issues(Some(git), &root, &dev_branch, db);
        out.catalogs.insert(
            repo.id,
            CatalogRevision {
                generation: crate::sync::shared::lifecycle_generation(repo.id, &root),
                root,
                dev: dev_branch,
                mode: state.rule_proposals_mode,
                tips: cats.tips.clone(),
            },
        );
        if !cats.any {
            out.scan_errors.push(format!("{}: no dev catalog", label));
        }
        for issue in catalog_issues {
            out.scan_errors
                .push(format!("{}: catalog read: {}", label, issue));
        }
        let acceptances = match db.list_rule_acceptances(repo.id) {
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

pub(crate) fn auto_decide_rule_proposals(
    db: &AppDb,
    claude_dir: Option<&Path>,
) -> AutoDecideOutcome {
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
        resume_auto_intents(db, claude_dir, &mut out);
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
    resume_auto_intents(db, claude_dir, &mut out);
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

fn resume_auto_intents(db: &AppDb, claude_dir: Option<&Path>, out: &mut AutoDecideOutcome) {
    let pending = match db.list_unfinished_rule_acceptances() {
        Ok(rows) => rows,
        Err(e) => {
            out.errors.push(e.to_string());
            return;
        }
    };
    for a in pending
        .into_iter()
        .filter(|a| a.auto_decided && a.status != acceptance_status::RENDERED)
    {
        match decide_in(
            db,
            a.repo_id,
            &a.rule,
            &a.proposer_login,
            &a.decided_rev,
            &a.action,
            claude_dir,
        ) {
            Ok(row) if row.status == acceptance_status::CONFLICTED => {
                out.errors
                    .push(format!("{}: canon changed before application", row.rule));
            }
            Ok(_) => {}
            Err(e) => {
                if a.status == acceptance_status::PREPARED {
                    if let Err(mark) = db.block_prepared_rule_receipt(&a) {
                        out.errors.push(mark.to_string());
                    }
                }
                out.errors
                    .push(format!("{}.{}: {e}", a.rule, a.proposer_login));
            }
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
    let decided_by = db.github_login().unwrap_or_default().to_ascii_lowercase();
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
    let _holds: Vec<_> = guards.iter().map(|g| g.lock().unwrap()).collect();
    let owners: Vec<_> = catalogs
        .iter()
        .map(|(&id, c)| (id, c.root.to_string_lossy().into_owned(), c.mode.clone()))
        .collect();
    let prepared = db.prepare_auto_acceptances(&intents, Some(&owners), || {
        for (&id, catalog) in catalogs {
            let repo = db.get_repository(id).map_err(|e| e.to_string())?;
            let root = repo_root(&repo)?;
            if root != catalog.root
                || crate::sync::shared::lifecycle_generation(id, &root) != catalog.generation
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
    Ok(summarize_proposals(&db, scan_open_candidates(&db)))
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
    db: State<AppDb>,
    repo_id: i64,
    rule: String,
    proposer_login: String,
    expected_rev: String,
    action: String,
) -> Result<RuleAcceptance, String> {
    if action != decision_action::ACCEPT && action != decision_action::REJECT {
        return Err(format!("action must be accept|reject, got {}", action));
    }
    decide(&db, repo_id, &rule, &proposer_login, &expected_rev, &action)
}

/// The explicit actions a `conflicted` acceptance waits for — there is no
/// automatic transition out of a canon divergence:
///
/// - `apply`   — force the proposal's snapshot over the diverged canon
///               (forced txn, then delivery resumes toward `rendered`);
/// - `dismiss` — leave the local application (`superseded`); the receipt
///               keeps publishing regardless — `pub_state` lives its own life.
#[tauri::command(async)]
pub fn resolve_rule_acceptance_conflict(
    db: State<AppDb>,
    repo_id: i64,
    rule: String,
    proposer_login: String,
    decided_rev: String,
    resolution: String,
) -> Result<RuleAcceptance, String> {
    let a = db
        .get_rule_acceptance(repo_id, &rule, &proposer_login, &decided_rev)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{}.{}: no such acceptance", rule, proposer_login))?;
    if a.status != acceptance_status::CONFLICTED {
        return Err(format!(
            "{}.{}: not conflicted (status {})",
            rule, proposer_login, a.status
        ));
    }
    match resolution.as_str() {
        "apply" => {
            // The forced txn the conflicted state was waiting for: the
            // snapshot goes over whatever the canon holds now.
            let file_name = format!("skill.{}.md.tmpl", a.rule);
            db.upsert_template_file("_global", &file_name, &a.proposal_text, true)
                .map_err(|e| e.to_string())?;
            let canon_hash = rp::sha256_hex(a.proposal_text.as_bytes());
            let mut a = a.clone();
            db.set_rule_acceptance_status(
                repo_id,
                &rule,
                &proposer_login,
                &decided_rev,
                acceptance_status::APPLIED,
                Some(&canon_hash),
            )
            .map_err(|e| e.to_string())?;
            a.status = acceptance_status::APPLIED.to_string();
            a.canon_hash = Some(canon_hash);
            apply_decision(&db, &a, dirs::home_dir().as_deref())
        }
        "dismiss" => {
            let mut a = a.clone();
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
        let a = db
            .get_rule_acceptance(1, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        let a = apply_decision(&db, &a, None).unwrap();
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
        let a = db
            .get_rule_acceptance(1, "sdh-alpha", "helper", &rev)
            .unwrap()
            .unwrap();
        let a = apply_decision(&db, &a, None).unwrap();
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
                apply_decision(&db, &choice, None).unwrap()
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
    fn dismiss_leaves_the_application_and_the_receipt_keeps_its_state() {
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
        // Superseded stays publishable — its receipt must still reach dev.
        assert!(db
            .list_publishable_rule_acceptances()
            .unwrap()
            .iter()
            .any(|x| x.decided_rev == rev));
    }
}
