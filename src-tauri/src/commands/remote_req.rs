use crate::{
    db::AppDb,
    git_ops::{cached_git, shared_git},
    sync::topology::{exchange::Revision, remote_req as req},
};
use tauri::State;
use uuid::Uuid;

#[tauri::command(async)]
pub fn prepare_remote_req(
    db: State<AppDb>,
    input: req::Registration,
) -> Result<req::Review, String> {
    req::prepare(&db, &shared_git()?, input)
}

#[tauri::command]
pub fn remote_req_review_status(
    db: State<AppDb>,
    request_id: Uuid,
) -> Result<req::ReviewStatus, String> {
    req::review_status(&db, request_id)
}

#[tauri::command(async)]
pub fn approve_remote_req(
    db: State<AppDb>,
    request_id: Uuid,
    public_metadata: bool,
) -> Result<Option<String>, String> {
    req::approve(&db, &shared_git()?, request_id, public_metadata)
}

#[tauri::command(async)]
pub fn list_remote_req(db: State<AppDb>, project_id: i64) -> Result<Vec<req::RouteStatus>, String> {
    // Polled by every project screen: reading works with an outdated Git too.
    let git = cached_git().ok_or("Git unavailable")?;
    req::list(&db, &git, project_id)
}

#[tauri::command(async)]
pub fn confirm_remote_req(
    db: State<AppDb>,
    project_id: i64,
    id: String,
    filename: String,
    revision: Revision,
) -> Result<(), String> {
    req::confirm(&db, &shared_git()?, project_id, &id, &filename, revision)
}

#[tauri::command(async)]
pub fn revoke_remote_req(db: State<AppDb>, project_id: i64, id: String) -> Result<(), String> {
    req::set_revoked(&db, project_id, &id)
}

#[tauri::command(async)]
pub fn publish_public_remote_req(
    db: State<AppDb>,
    project_id: i64,
    id: String,
    filename: String,
    sender: String,
    revision: Revision,
    shared_review: Option<req::PublicReview>,
) -> Result<(), String> {
    req::publish_public(
        &db,
        &shared_git()?,
        project_id,
        &id,
        &filename,
        &sender,
        revision,
        shared_review,
    )
}
