use crate::db::AppDb;
use crate::models::*;
use tauri::State;

// ── Project commands ──────────────────────────────────────────────────────────

#[tauri::command]
pub fn create_project(
    db: State<AppDb>,
    name: String,
    description: Option<String>,
    project_type: String,
) -> Result<Project, String> {
    if !PROJECT_TYPES.contains(&project_type.as_str()) {
        return Err(format!("Invalid project_type: {}", project_type));
    }
    if !crate::sync::is_project_folder(&name) {
        return Err(format!(
            "a project cannot be named {name:?}: the name is used as a folder"
        ));
    }
    db.create_project(&name, description.as_deref(), &project_type)
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn list_projects(db: State<AppDb>) -> Result<Vec<Project>, String> {
    db.list_projects().map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn list_topology_evidence_requests(
    db: State<AppDb>,
) -> Vec<crate::sync::topology::EvidenceRequest> {
    crate::sync::topology::evidence_requests(&db)
}

#[tauri::command]
pub fn submit_topology_evidence(
    db: State<AppDb>,
    request_id: uuid::Uuid,
    evidence: crate::sync::topology::Evidence,
) {
    let repo = db.topology_privacy.repo_of(request_id);
    if crate::sync::topology::accept_evidence(&db, request_id, evidence) {
        // Chronology dispatch is independent of ordinary autosync. Evidence for
        // a remote requirement belongs to no owner pass: those never read it.
        match repo {
            Some(id) => crate::startup::wake_repo_chronology(id),
            None => crate::startup::look_now(),
        }
    }
}

#[tauri::command(async)]
pub fn topology_publication_status(
    db: State<AppDb>,
    repo_id: Option<i64>,
    project_id: Option<i64>,
) -> Option<crate::sync::topology::PublicationStatus> {
    crate::sync::topology::publication_status(&db, repo_id, project_id)
}

#[tauri::command]
pub fn update_project(
    db: State<AppDb>,
    id: i64,
    name: String,
    description: Option<String>,
) -> Result<Project, String> {
    if !crate::sync::is_project_folder(&name) {
        return Err(format!(
            "a project cannot be named {name:?}: the name is used as a folder"
        ));
    }
    db.update_project(id, &name, description.as_deref())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_project(db: State<AppDb>, id: i64) -> Result<(), String> {
    db.delete_project(id).map_err(|e| e.to_string())
}

// T-000136: toggle the per-project auto-sync opt-in flag from the UI.
#[tauri::command]
pub fn set_project_auto_sync(
    db: State<AppDb>,
    project_id: i64,
    enabled: bool,
) -> Result<(), String> {
    db.set_project_auto_sync(project_id, enabled)
        .map_err(|e| e.to_string())
}

// ── Microservice connection commands (F-012) ─────────────────────────────────

#[tauri::command]
pub fn connect_microservice(
    db: State<AppDb>,
    project_id: i64,
    microservice_project_id: i64,
) -> Result<(), String> {
    db.connect_microservice(project_id, microservice_project_id)
}

#[tauri::command]
pub fn disconnect_microservice(
    db: State<AppDb>,
    project_id: i64,
    microservice_project_id: i64,
) -> Result<(), String> {
    db.disconnect_microservice(project_id, microservice_project_id)
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn list_project_microservices(db: State<AppDb>, project_id: i64) -> Result<Vec<i64>, String> {
    db.list_project_microservices(project_id)
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn list_microservice_projects(db: State<AppDb>) -> Result<Vec<Project>, String> {
    db.list_microservice_projects().map_err(|e| e.to_string())
}

// ── Codex connection commands (T-000168) ─────────────────────────────────────

#[tauri::command]
pub fn connect_codex(
    db: State<AppDb>,
    project_id: i64,
    codex_project_id: i64,
) -> Result<(), String> {
    db.connect_codex(project_id, codex_project_id)
}

#[tauri::command(async)]
pub fn list_connected_codices(db: State<AppDb>, project_id: i64) -> Result<Vec<i64>, String> {
    db.list_connected_codices(project_id)
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn list_codex_projects(db: State<AppDb>) -> Result<Vec<Project>, String> {
    db.list_codex_projects().map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn list_parents_of_microservice(
    db: State<AppDb>,
    ms_project_id: i64,
) -> Result<Vec<Project>, String> {
    db.list_parents_of_microservice(ms_project_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn update_project_type(db: State<AppDb>, id: i64, new_type: String) -> Result<Project, String> {
    db.update_project_type(id, &new_type)
}

#[tauri::command]
pub fn server_repo_of_microservice(
    db: State<AppDb>,
    ms_project_id: i64,
) -> Result<Repository, String> {
    db.server_repo_of_microservice(ms_project_id)
}
