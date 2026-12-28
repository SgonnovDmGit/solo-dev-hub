use crate::db::AppDb;
use crate::models::*;
use crate::{db, export, sync};
use chrono;
use tauri::{AppHandle, Manager, State};

// ── File-based bug read/write ─────────────────────────────────────────────────

#[tauri::command(async)]
pub fn read_bugs_from_file(file_path: String) -> Result<ReadBugsResult, String> {
    let path = std::path::Path::new(&file_path);
    if !path.exists() {
        return Ok(ReadBugsResult {
            bugs: vec![],
            warnings: vec![],
        });
    }
    let content = crate::export::read_to_string_lossy(path).map_err(|e| e.to_string())?;

    // Detect format: legacy starts with "# Bug List:", new format does not
    if content.trim_start().starts_with("# Bug List:") {
        // Legacy format — parse with old parser, map to new FileBugNote fields
        let parsed = export::parse_markdown_legacy(&content)
            .ok_or_else(|| "Failed to parse legacy markdown header".to_string())?;

        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let mut counter = 0u32;
        let bugs: Vec<FileBugNote> = parsed
            .bugs
            .iter()
            .map(|b| {
                counter += 1;
                let severity = match b.priority.as_str() {
                    "high" => "major",
                    "critical" => "critical",
                    _ => "minor", // low, medium → minor
                };
                let status = if b.is_resolved { "confirmed" } else { "open" };
                // F-026 v2 format: no screen/reproduction fields.
                // Merge legacy `description` (body text) into the single description field.
                let description = match &b.description {
                    Some(body) if !body.is_empty() => format!("{}\n\n{}", b.title, body),
                    _ => b.title.clone(),
                };
                FileBugNote {
                    id: format!("B-{:06}", counter),
                    date: b.created_at.clone().unwrap_or_else(|| today.clone()),
                    description,
                    severity: severity.to_string(),
                    category: b.category.clone(),
                    status: status.to_string(),
                    fix_attempts: b.fix_attempts,
                    comment: None,
                }
            })
            .collect();

        let mut warnings: Vec<String> = vec![];
        if parsed.skipped_lines > 0 {
            warnings.push(format!(
                "{} line(s) could not be parsed",
                parsed.skipped_lines
            ));
        }

        Ok(ReadBugsResult { bugs, warnings })
    } else {
        // New format
        let (bugs, warnings) = export::parse_bug_reports(&content);
        Ok(ReadBugsResult { bugs, warnings })
    }
}

#[tauri::command]
pub fn write_bugs_to_file(
    file_path: String,
    repo_root: String,
    bugs: Vec<FileBugNote>,
) -> Result<(), String> {
    // B-001: guard against writing into a moved/deleted repo folder.
    sync::ensure_root_exists(std::path::Path::new(&repo_root))?;
    let path = std::path::Path::new(&file_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let md = export::generate_bug_reports(&bugs);
    std::fs::write(path, md).map_err(|e| e.to_string())?;
    Ok(())
}

// ── Bugs (v0.16.0, SQLite SoT) ───────────────────────────────────────────────

/// Idempotent lazy MD→DB migration for a repo. Call BEFORE reconcile.
/// Returns report with imported/archived counts; `already=true` means it
/// was already migrated on a prior call (no-op).
#[tauri::command(async)]
pub fn ensure_bugs_migrated(db: State<AppDb>, repo_id: i64) -> Result<MigrationReport, String> {
    let guard = sync::shared::specs_policy_guard(repo_id);
    let _lock = guard.lock().unwrap();
    sync::migrate_bugs_for_repo(&db, repo_id)
}

/// 2-way sync MD ↔ DB: ingest LLM-edited status/comment from MD, silently
/// correct protected-field mismatches and restore deleted rows via regen.
/// Caller must have migrated the repo first — returns Err otherwise.
#[tauri::command(async)]
pub fn reconcile_bugs_for_repo(db: State<AppDb>, repo_id: i64) -> Result<(), String> {
    let guard = sync::shared::specs_policy_guard(repo_id);
    let _lock = guard.lock().unwrap();
    sync::reconcile_bugs_for_repo(&db, repo_id)
}

fn reconcile_before_bug_action(db: &AppDb, repo_id: i64) -> Result<(), String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let snapshot = sync::shared::chronology_for_mirror(db, &repo, &["docs/bug-reports.md"])?;
    if let Some(snapshot) = &snapshot {
        // The action below can regenerate MD, unlike a read-only import.
        snapshot.require_clean_for_bug_write()?;
    }
    if db
        .get_bugs_migrated_at(repo_id)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return sync::migrate_bugs_for_repo(db, repo_id).map(|_| ());
    }
    match sync::reconcile_bugs_for_snapshot(db, &repo, snapshot.as_ref()) {
        // The action ends with a rewrite of the file; it must not run over
        // rows that were never read.
        Err(e) if snapshot.is_some() || e == sync::bugs::INVALID_ROWS => Err(e),
        _ => Ok(()),
    }
}

#[derive(serde::Serialize)]
pub struct ReconcileAllReport {
    repos_scanned: usize,
    errors: Vec<SyncIssue>,
}

/// B-000016 (dogfood follow-up): portfolio-wide reconcile for Dashboard ↻.
/// Walks every repo and runs MD→DB reconcile for bugs + tasks. No cross-repo
/// file copies (those live in `sync_project` per-project). "Not migrated yet"
/// errors are suppressed — that's normal for newly added repos before their
/// first ensure_*_migrated call. Report chronology outcomes separately; a
/// document reconciliation failure without a concrete action is diagnostic.
#[tauri::command]
pub async fn reconcile_all_projects(
    app: AppHandle,
    progress: tauri::ipc::Channel<(usize, usize)>,
) -> Result<ReconcileAllReport, String> {
    // Git waits and mutex contention must not consume the async executor's
    // last worker on a small VM. Only the IPC result is awaited on it.
    tauri::async_runtime::spawn_blocking(move || {
        reconcile_portfolio(&app.state::<AppDb>(), progress)
    })
    .await
    .map_err(|e| format!("portfolio refresh failed: {e}"))?
}

fn reconcile_portfolio(
    db: &AppDb,
    progress: tauri::ipc::Channel<(usize, usize)>,
) -> Result<ReconcileAllReport, String> {
    let repos = db.list_all_repos().map_err(|e| e.to_string())?;
    let repos_scanned = repos.len();
    let mut errors: Vec<SyncIssue> = Vec::new();

    let _ = progress.send((0, repos_scanned));
    for (i, listed) in repos.into_iter().enumerate() {
        let guard = sync::shared::specs_policy_guard(listed.id);
        let _lock = guard.lock().unwrap();
        // The binding can change while the worker is on the previous repo.
        let r = match db.get_repository(listed.id) {
            Ok(r) => r,
            Err(e) => {
                errors.push(SyncIssue::lookup(lookup::REPOS, listed.display_name()).detail(e));
                let _ = progress.send((i + 1, repos_scanned));
                continue;
            }
        };
        let snapshot = match sync::shared::chronology_for_mirror(
            db,
            &r,
            &["docs/todo.md", "docs/done.md", "docs/bug-reports.md"],
        ) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                errors.push(sync::shared::mirror_issue(&r, &e).unwrap_or_else(|| {
                    SyncIssue::new(SyncIssueCode::SharedClockDegraded, r.display_name())
                        .target(sync::edit_clocks::PROTOCOL_PATH)
                        .detail(e)
                }));
                let _ = progress.send((i + 1, repos_scanned));
                continue;
            }
        };
        // Bugs reconcile — silent-skip pre-migration state.
        if let Err(e) = sync::reconcile_bugs_for_snapshot(db, &r, snapshot.as_ref()) {
            if !e.contains("not migrated") {
                eprintln!("[portfolio repo={}] bug reconciliation: {e}", r.id);
            }
        }
        // The updated dashboard snapshot reports the effect of the task pass.
        if let Err(e) = sync::sync_tasks_for_snapshot(db, &r, snapshot.as_ref()) {
            eprintln!("[portfolio repo={}] task reconciliation: {e}", r.id);
        }
        let _ = progress.send((i + 1, repos_scanned));
    }
    Ok(ReconcileAllReport {
        repos_scanned,
        errors,
    })
}

/// List bugs for a repo as frontend DTOs. `include_confirmed=false` excludes
/// archived bugs (default for BugNotes list view). `=true` includes them
/// (used when user toggles "Показать закрытые").
#[tauri::command(async)]
pub fn read_bugs_from_db(
    db: State<AppDb>,
    repo_id: i64,
    include_confirmed: bool,
) -> Result<Vec<BugView>, String> {
    let bugs = db
        .list_bugs_by_repo(repo_id, include_confirmed)
        .map_err(|e| e.to_string())?;
    Ok(bugs.iter().map(|b| b.to_view()).collect())
}

/// Count of `status='confirmed'` bugs for the "Показать закрытые (N)" label.
#[tauri::command(async)]
pub fn count_confirmed_bugs(db: State<AppDb>, repo_id: i64) -> Result<i64, String> {
    db.count_confirmed_bugs(repo_id).map_err(|e| e.to_string())
}

/// Create a new bug via app UI (+ Add button). Starts in `created` status
/// with `fix_attempts=0`. `numeric_id` auto-allocated as max+1 per-repo, or
/// max+1 inside this install's number band when the repo is shared.
/// Regenerates `docs/bug-reports.md` from DB so the new row is visible to LLM.
#[tauri::command(async)]
pub fn create_bug(
    db: State<AppDb>,
    repo_id: i64,
    description: String,
    severity: String,
    category: String,
) -> Result<BugView, String> {
    // T-000128: ingest any pending LLM MD edits (status/comment) BEFORE the
    // DB mutation so the final regen doesn't overwrite them with stale DB
    // state. "not migrated" errors are expected on first call and ignored.
    let guard = sync::shared::specs_policy_guard(repo_id);
    let _lock = guard.lock().unwrap();
    reconcile_before_bug_action(&db, repo_id)?;
    // F-000044: in a shared repo the number comes from this install's band.
    let nid = sync::shared_structure::allocate_bug_numeric_id(&db, repo_id)?;
    let now = db::utc_now_rfc3339();
    let bug = db
        .insert_bug(
            repo_id,
            nid,
            &now,
            &description,
            &severity,
            &category,
            "created",
            0,
            None,
            None,
        )
        .map_err(|e| e.to_string())?;
    db.insert_bug_event(bug.id, "created", None, Some("created"), &bug.created_at)
        .map_err(|e| e.to_string())?;
    let _ = sync::regenerate_bugs_md(&db, repo_id);
    Ok(bug.to_view())
}

/// Mark a bug as confirmed (✓ button). Valid from `testing` status only.
/// Sets `confirmed_at` to current UTC. Row stays in DB with status='confirmed';
/// it drops out of MD on regen.
#[tauri::command(async)]
pub fn resolve_bug(db: State<AppDb>, repo_id: i64, display_id: String) -> Result<BugView, String> {
    let guard = sync::shared::specs_policy_guard(repo_id);
    let _lock = guard.lock().unwrap();
    // T-000128: reconcile LLM MD edits before reading + mutating.
    reconcile_before_bug_action(&db, repo_id)?;
    let bug = db
        .get_bug_by_display_id(repo_id, &display_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("bug {} not found", display_id))?;
    if bug.status != "testing" {
        return Err(format!(
            "cannot confirm from status '{}' — must be in 'testing' first",
            bug.status
        ));
    }
    let now = db::utc_now_rfc3339();
    db.update_bug_status(bug.id, "confirmed", None, Some(&now))
        .map_err(|e| e.to_string())?;
    db.insert_bug_event(
        bug.id,
        "confirmed",
        Some("testing"),
        Some("confirmed"),
        &now,
    )
    .map_err(|e| e.to_string())?;
    let refreshed = db
        .get_bug_by_id(bug.id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "bug vanished after update".to_string())?;
    let _ = sync::regenerate_bugs_md(&db, repo_id);
    Ok(refreshed.to_view())
}

/// Update user-owned fields on an existing bug. Any of description/severity/
/// category/comment can be updated individually via `Some(_)`; `None` leaves
/// the DB value unchanged. `comment: Some(None)` explicitly clears the field
/// (distinguished from "don't touch comment" which is outer `None`).
/// Always regenerates MD so the new values propagate to the LLM-facing view.
/// Update user-owned fields. Any of the optional args = `None` leaves the DB value
/// unchanged. For `comment`, `Some("")` clears the field (DB NULL); `Some("text")` sets it.
#[tauri::command(async)]
pub fn update_bug_fields(
    db: State<AppDb>,
    repo_id: i64,
    display_id: String,
    description: Option<String>,
    severity: Option<String>,
    category: Option<String>,
    comment: Option<String>,
) -> Result<BugView, String> {
    // T-000128: reconcile LLM MD edits before user-field update so LLM
    // status/comment edits aren't clobbered by the final regen.
    let guard = sync::shared::specs_policy_guard(repo_id);
    let _lock = guard.lock().unwrap();
    reconcile_before_bug_action(&db, repo_id)?;
    let bug = db
        .get_bug_by_display_id(repo_id, &display_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("bug {} not found", display_id))?;
    // Map comment: None → don't touch; Some("") → clear to NULL; Some("x") → set
    let comment_arg = comment
        .as_ref()
        .map(|s| if s.is_empty() { None } else { Some(s.as_str()) });
    db.update_bug_fields(
        bug.id,
        description.as_deref(),
        severity.as_deref(),
        category.as_deref(),
        comment_arg,
    )
    .map_err(|e| e.to_string())?;
    let refreshed = db
        .get_bug_by_id(bug.id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "bug vanished after update".to_string())?;
    let _ = sync::regenerate_bugs_md(&db, repo_id);
    Ok(refreshed.to_view())
}

/// Hard-delete a bug. UI gates visibility to `status='created'` (accidental
/// creation escape hatch). For real closed bugs, use `resolve_bug` — the row
/// stays in DB for history.
#[tauri::command(async)]
pub fn delete_bug(db: State<AppDb>, repo_id: i64, display_id: String) -> Result<(), String> {
    let guard = sync::shared::specs_policy_guard(repo_id);
    let _lock = guard.lock().unwrap();
    // T-000128: reconcile LLM MD edits for OTHER bugs before deleting this one.
    reconcile_before_bug_action(&db, repo_id)?;
    let bug = db
        .get_bug_by_display_id(repo_id, &display_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("bug {} not found", display_id))?;
    db.delete_bug(bug.id).map_err(|e| e.to_string())?;
    let _ = sync::regenerate_bugs_md(&db, repo_id);
    Ok(())
}

/// Mark a bug as rejected (✗ button). Valid from `testing` status only.
/// Row stays in MD — `rejected` is not terminal, next fix attempt loops
/// back to `in-progress → testing`.
#[tauri::command(async)]
pub fn reject_bug(db: State<AppDb>, repo_id: i64, display_id: String) -> Result<BugView, String> {
    let guard = sync::shared::specs_policy_guard(repo_id);
    let _lock = guard.lock().unwrap();
    // T-000128: reconcile LLM MD edits before rejecting (LLM may have edited
    // comment with rejection rationale that should reach DB first).
    reconcile_before_bug_action(&db, repo_id)?;
    let bug = db
        .get_bug_by_display_id(repo_id, &display_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("bug {} not found", display_id))?;
    if bug.status != "testing" {
        return Err(format!(
            "cannot reject from status '{}' — must be in 'testing' first",
            bug.status
        ));
    }
    let now = db::utc_now_rfc3339();
    db.update_bug_status(bug.id, "rejected", None, None)
        .map_err(|e| e.to_string())?;
    db.insert_bug_event(bug.id, "rejected", Some("testing"), Some("rejected"), &now)
        .map_err(|e| e.to_string())?;
    let refreshed = db
        .get_bug_by_id(bug.id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "bug vanished after update".to_string())?;
    let _ = sync::regenerate_bugs_md(&db, repo_id);
    Ok(refreshed.to_view())
}

/// T-000130: reopen a `confirmed` or `rejected` bug back to `testing` so the
/// user can undo an accidental ✓ or ✗ verdict. Reopen is a user-initiated
/// rollback — not a new fix attempt — so `fix_attempts` is preserved and the
/// `entered_testing` invariant (`COUNT(bug_events.entered_testing) ==
/// bugs.fix_attempts`) holds. A `reopened` bug_event is logged so Dashboard /
/// activity feed see the action, but it does NOT contribute to KPI5
/// (avg attempts per closed in period) which filters by `entered_testing`.
/// `confirmed_at` and `archived_from_md_at` are cleared so the bug rejoins the
/// "active" set and reappears in MD on next regen.
#[tauri::command(async)]
pub fn reopen_bug(db: State<AppDb>, repo_id: i64, display_id: String) -> Result<BugView, String> {
    let guard = sync::shared::specs_policy_guard(repo_id);
    let _lock = guard.lock().unwrap();
    // T-000128: reconcile LLM MD edits before mutating.
    reconcile_before_bug_action(&db, repo_id)?;
    let bug = db
        .get_bug_by_display_id(repo_id, &display_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("bug {} not found", display_id))?;
    if bug.status != "confirmed" && bug.status != "rejected" {
        return Err(format!(
            "cannot reopen from status '{}' — must be 'confirmed' or 'rejected'",
            bug.status
        ));
    }
    let from_status = bug.status.clone();
    let now = db::utc_now_rfc3339();
    db.reopen_bug(bug.id).map_err(|e| e.to_string())?;
    db.insert_bug_event(
        bug.id,
        "reopened",
        Some(from_status.as_str()),
        Some("testing"),
        &now,
    )
    .map_err(|e| e.to_string())?;
    let refreshed = db
        .get_bug_by_id(bug.id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "bug vanished after update".to_string())?;
    let _ = sync::regenerate_bugs_md(&db, repo_id);
    Ok(refreshed.to_view())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T-000332: every bug button ends with a rewrite of the file, so it must
    /// stop while the file holds a row nobody has read.
    #[test]
    fn a_bug_action_stops_on_an_unreadable_row_but_not_on_a_missing_folder() {
        let db = AppDb::new(std::path::PathBuf::from(":memory:")).unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let docs = tmp.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(
            docs.join("bug-reports.md"),
            "- B-000001 | 2026-03-01 | bug | minor | other | testing | 0 | a|b\n",
        )
        .unwrap();
        let repo = db
            .insert_local_repository(tmp.path().to_str().unwrap(), "r", None, None)
            .unwrap();
        db.set_bugs_migrated_at(repo.id, "2026-03-01T00:00:00Z")
            .unwrap();
        assert_eq!(
            reconcile_before_bug_action(&db, repo.id).unwrap_err(),
            sync::bugs::INVALID_ROWS
        );

        let gone = tmp.path().join("gone");
        db.set_repo_local_path(repo.id, Some(gone.to_str().unwrap()))
            .unwrap();
        reconcile_before_bug_action(&db, repo.id).unwrap();
        assert!(!gone.exists());
    }
}
