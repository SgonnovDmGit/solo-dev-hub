// F-000044 / T-000220: thin Tauri commands over `sync::shared`. All of them
// spawn git, so all run off the UI thread.

use crate::db::AppDb;
use crate::git_ops::{cached_git, shared_git};
use crate::models::{
    ExchangeHold, IgnoreFix, MemberOptions, ParticipantActivity, SharedDisableResult,
    SharedMergeResult, SharedPreflight,
};
use crate::sync::shared;
use crate::sync::shared_structure::{ApproveJoinResult, JoinRequest, ProjectStructure};
use tauri::State;

/// For what an installation with an outdated Git may still do: read, and
/// switch shared mode off.
fn any_git() -> Result<crate::git_ops::GitBinary, String> {
    cached_git().ok_or_else(|| "git is not available on this machine".to_string())
}

/// What stands between the owner and switching shared mode on for a repo.
#[tauri::command(async)]
pub fn shared_mode_preflight(db: State<AppDb>, repo_id: i64) -> Result<SharedPreflight, String> {
    shared::shared_mode_preflight(&db, &shared_git()?, repo_id)
}

/// A changed proposal requires a fresh confirmation, even for an empty set.
#[tauri::command(async)]
pub fn enable_shared_mode(
    db: State<AppDb>,
    repo_id: i64,
    snapshot_id: String,
) -> Result<Option<SharedPreflight>, String> {
    shared::enable_confirmed(&db, &shared_git()?, repo_id, &snapshot_id, false)
}

#[tauri::command(async)]
pub fn fix_inoutbox_ignore(
    db: State<AppDb>,
    repo_id: i64,
    snapshot_id: String,
) -> Result<IgnoreFix, String> {
    shared::fix_inoutbox_ignore(&db, &shared_git()?, repo_id, &snapshot_id)
}

/// T-000227: store the outcome of a GitHub administrator check made by the
/// frontend (`repos.getCollaboratorPermissionLevel`). Returns true when `login`
/// became an administrator of the repo with this call (it was not one before).
/// The backend never calls GitHub; a failed check is simply not reported.
#[tauri::command]
pub fn set_shared_admin_verified(
    db: State<AppDb>,
    repo_full_name: String,
    login: String,
    admin: bool,
) -> Result<bool, String> {
    crate::sync::shared_structure::record_admin_verification(&db, &repo_full_name, &login, admin)
}

/// T-000243: the owner's per-repo `docs/superpowers/` switch (the checkbox
/// next to the shared-mode switch). The backend re-checks the authority — a
/// known GitHub login and owner / verified-administrator rights for the repo,
/// the same trust rule as enabling sharing — so a contributor, a pending
/// helper or an unknown login is refused, also through a direct IPC call.
/// Settable before sharing is enabled; the next sync publishes the flag in
/// `.sdh/project.json`, re-renders `.gitignore` and narrows the pathspecs.
///
/// T-000243 review (second pass): `(async)` like the neighbours. The setter
/// waits on the per-repo policy guard, which phase B holds across its commit
/// and push (network, up to the git timeouts) — as a plain synchronous
/// command that wait ran on the Tauri main/UI thread and froze the window for
/// as long as the sync was in flight. `(async)` runs the body on the async
/// runtime's worker thread, so only this call waits; the UI stays responsive
/// (the TS `invoke` was already async, nothing changes for the frontend).
#[tauri::command(async)]
pub fn set_repo_share_specs(
    db: State<AppDb>,
    repo_id: i64,
    share_specs: bool,
) -> Result<Option<String>, String> {
    shared::set_repo_share_specs(&db, repo_id, share_specs)
}

/// T-000264: the owner's per-repo rule-proposals mode switch — 'auto' lets
/// the post-pass machine accept conflict-free proposals without a click,
/// 'manual' keeps every proposal waiting for the owner. Unlike the specs
/// switch this needs no policy guard and no capability verification: the mode
/// is installation-local, changes nothing in the shared content, and is read
/// only by the post-pass auto-decider, which runs after the sync pass — and
/// its guard — is over. A contributor / pending install is still refused: it
/// never decides proposals, so the switch would be a lie there.
#[tauri::command]
pub fn set_repo_rule_proposals_mode(
    db: State<AppDb>,
    repo_id: i64,
    mode: String,
) -> Result<(), String> {
    if mode != "auto" && mode != "manual" {
        return Err(format!("mode must be auto|manual, got {}", mode));
    }
    let state = db.get_shared_state(repo_id).map_err(|e| e.to_string())?;
    if matches!(
        state.shared_role.as_deref(),
        Some("contributor") | Some("pending")
    ) {
        return Err(format!(
            "the proposals-mode switch belongs to the repo's main: this install participates as a {}",
            state.shared_role.unwrap_or_default()
        ));
    }
    db.set_repo_rule_proposals_mode(repo_id, &mode)
        .map_err(|e| e.to_string())
}

/// Switch shared mode off; the deletion of `.sdh/` is committed and pushed now.
#[tauri::command(async)]
pub fn disable_shared_mode(db: State<AppDb>, repo_id: i64) -> Result<SharedDisableResult, String> {
    shared::disable_shared_mode(&db, &any_git()?, repo_id)
}

/// Owner only: approve the join request of `login`; the approval commits and
/// pushes itself now (`published` in the result), the next sync is the
/// fallback when it cannot.
#[tauri::command(async)]
pub fn approve_join_request(
    db: State<AppDb>,
    repo_id: i64,
    login: String,
    branch: String,
) -> Result<ApproveJoinResult, String> {
    shared::approve_join_request_for(&db, Some(&shared_git()?), repo_id, &login, Some(&branch))
}

/// T-000362: why letters of this repo are not moving, from the last passes.
#[tauri::command]
pub fn shared_exchange_holds(db: State<AppDb>, repo_id: i64) -> Vec<ExchangeHold> {
    shared::holds::of(&db, repo_id)
}

/// T-000358, owner only: what `login` can be moved to, and what removing them
/// means.
#[tauri::command(async)]
pub fn shared_member_options(
    db: State<AppDb>,
    repo_id: i64,
    login: String,
) -> Result<MemberOptions, String> {
    shared::member_options(&db, &shared_git()?, repo_id, &login)
}

/// T-000358, owner only: give `login` another branch, or remove them (`None`).
#[tauri::command(async)]
pub fn change_shared_member(
    db: State<AppDb>,
    repo_id: i64,
    login: String,
    branch: Option<String>,
) -> Result<ProjectStructure, String> {
    let next = shared::change_member(&db, &shared_git()?, repo_id, &login, branch.as_deref())?;
    crate::startup::wake_repo_chronology(repo_id);
    Ok(next)
}

/// T-000358: a removed participant asks the owner to take them back.
#[tauri::command(async)]
pub fn ask_to_return(db: State<AppDb>, repo_id: i64) -> Result<(), String> {
    shared::ask_to_return(&db, repo_id)
}

/// Contributor: trust the owner's changed dev branch.
/// Async: it waits on the per-repo policy guard, which phase B holds across
/// git/network work — a sync command would freeze the UI thread.
#[tauri::command(async)]
pub fn accept_new_main_branch(db: State<AppDb>, repo_id: i64) -> Result<(), String> {
    shared::accept_new_main_branch(&db, repo_id)
}

/// The "merge" button: merge `origin/<current branch>` into the current branch.
#[tauri::command(async)]
pub fn merge_shared_upstream(db: State<AppDb>, repo_id: i64) -> Result<SharedMergeResult, String> {
    shared::merge_shared_upstream(&db, &shared_git()?, repo_id)
}

/// Read the last observation; the IPC neither scans history nor writes Git.
#[tauri::command]
pub(crate) fn shared_chronology_status(db: State<AppDb>, repo_id: i64) -> shared::ChronologyStatus {
    shared::maintenance_status(&db, repo_id)
}

/// The shared repositories the frontend asks GitHub about in one query.
#[tauri::command(async)]
pub fn list_shared_head_targets(db: State<AppDb>) -> Vec<String> {
    shared::quiet::targets(&db)
}

/// Its answer. Branches only hint where to look: nothing is published on their
/// strength. A repository that became public stops being published (T-000345).
#[tauri::command(async)]
pub fn submit_shared_heads(db: State<AppDb>, answers: Vec<shared::quiet::PublishedHeads>) -> bool {
    let seen = shared::quiet::observe(&db, answers);
    if seen.moved || seen.visibility {
        crate::startup::look_now();
    }
    seen.visibility
}

/// T-000345: the owner agrees to publish SDH documents in a public repository.
#[tauri::command(async)]
pub fn allow_public_sharing(db: State<AppDb>, repo_id: i64) -> Result<(), String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let github = repo.github_name.ok_or("the repository is not on GitHub")?;
    let login = db.github_login().ok_or("the GitHub login is unknown")?;
    let admins = crate::sync::shared_structure::AdminVerified::load(&db);
    if !crate::sync::shared_structure::can_enable_shared(&github, &login, &admins) {
        return Err(crate::sync::shared_structure::refusal_not_owner_or_admin(
            &login, &github,
        ));
    }
    shared::public_hold::allow(&db, &github)?;
    shared::quiet::forget_named(&db, &github);
    crate::startup::look_now();
    Ok(())
}

#[tauri::command(async)]
pub fn list_join_requests(db: State<AppDb>, repo_id: i64) -> Result<Vec<JoinRequest>, String> {
    shared::list_join_requests(&db, cached_git().as_ref(), repo_id)
}

#[tauri::command]
pub fn queued_join_approvals(db: State<AppDb>, repo_id: i64) -> Vec<String> {
    shared::queued_join_approvals(&db, repo_id)
}

#[tauri::command(async)]
pub fn get_repo_structure(
    db: State<AppDb>,
    repo_id: i64,
) -> Result<Option<ProjectStructure>, String> {
    shared::get_repo_structure(&db, cached_git().as_ref(), repo_id)
}

/// Owner's view: when each participant's install last pushed a sync commit.
#[tauri::command(async)]
pub fn shared_participants_activity(
    db: State<AppDb>,
    repo_id: i64,
) -> Result<Vec<ParticipantActivity>, String> {
    shared::participants_activity(&db, &any_git()?, repo_id)
}
