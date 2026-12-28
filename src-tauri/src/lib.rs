mod crypto;
mod db;
mod export;
mod git_memo;
mod git_ops;
mod git_sync;
mod keyring_store;
mod merge_driver;
mod models;
mod startup;
mod sync;
mod template_meta;
mod template_render;
mod template_seeder;

#[allow(unused_imports)]
use chrono;
use db::AppDb;
use std::path::PathBuf;

fn get_db_path() -> PathBuf {
    let local = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
    let new_dir = local.join("solo-dev-hub");
    let new_db = new_dir.join("data.db");

    // T-000063: one-time copy-once migration from the legacy app dir.
    // We copy (not move) so that if the new build crashes mid-migration the
    // legacy SQLite stays intact as a recovery breadcrumb. The user can
    // delete the legacy folder manually once they're satisfied the rebrand
    // build works. Idempotent: only fires when new doesn't exist yet.
    if !new_db.exists() {
        let legacy_db = local.join("github-repo-manager").join("data.db");
        if legacy_db.exists() {
            std::fs::create_dir_all(&new_dir).ok();
            if let Err(e) = std::fs::copy(&legacy_db, &new_db) {
                eprintln!(
                    "warn: failed to migrate legacy DB {:?} → {:?}: {}",
                    legacy_db, new_db, e
                );
            }
        }
    }

    std::fs::create_dir_all(&new_dir).ok();
    new_db
}

mod commands;

// ── App entry point ───────────────────────────────────────────────────────────

/// F-000044 / T-000218: `main` calls this FIRST. When git invoked us as a merge
/// driver (`--merge-driver O A B P`) it does the merge and returns the exit
/// code; no database, keyring, window or Tauri runtime is touched. `None`
/// means a normal launch.
pub fn merge_driver_entry(args: Vec<String>) -> Option<i32> {
    merge_driver::run_from_args(&args)
}

/// T-000249: the Linux WebKitGTK webview idles near ~600 MB RSS — most of it
/// DMABUF renderer buffers, worst on virtualized GL (the MESA ZINK fallbacks
/// seen on the helper's VM). Disabling the renderer roughly halved the whole
/// app's RSS there (~963 → ~497 MB measured). Must be set before the webview
/// spawns, so `run()` calls this first. A user-provided value wins; `=0` is
/// the documented opt-out.
fn apply_linux_webkit_env() {
    #[cfg(target_os = "linux")]
    {
        const KEY: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";
        match std::env::var(KEY) {
            // Explicit opt-out — WEBKIT_DISABLE_* is a presence check, not a
            // value check, so `=0` still disables it. Removing the variable
            // entirely is the only way a user gets the renderer back.
            Ok(ref v) if v == "0" => std::env::remove_var(KEY),
            // Absent (or unreadable) → disable the renderer ourselves.
            Err(_) => std::env::set_var(KEY, "1"),
            // Any other user-set value is left alone.
            Ok(_) => {}
        }
    }
}

fn context() -> tauri::Context {
    tauri::generate_context!()
}

/// T-000338: say what happened instead of closing without a window. Nothing of
/// the app is loaded: its commands need the database.
fn show_database_error(path: &std::path::Path, error: &str) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
    eprintln!("Database {}: {error}", path.display());
    let folder = path.parent().unwrap_or(path).display().to_string();
    let text = format!(
        "Не удалось открыть или обновить базу Solo Dev Hub. Данные не удалены.\n\n\
         Причина: {error}\n\n\
         База и её копии (data.before-schema-*.db) лежат в папке:\n{folder}\n\n\
         The Solo Dev Hub database could not be opened or upgraded. Nothing was deleted; \
         the database and its copies are in the folder above."
    );
    let mut context = context();
    context.config_mut().app.windows.clear();
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(move |app| {
            let handle = app.handle().clone();
            app.dialog()
                .message(text)
                .title("Solo Dev Hub")
                .kind(MessageDialogKind::Error)
                .show(move |_| handle.exit(1));
            Ok(())
        })
        .build(context);
    match app {
        // Without a window the runtime would leave before the message is read.
        Ok(app) => app.run(|_, event| {
            if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
        }),
        Err(error) => eprintln!("Could not show the message: {error}"),
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    apply_linux_webkit_env();
    let path = get_db_path();
    let db = match AppDb::new(path.clone()) {
        Ok(db) => db,
        Err(error) => return show_database_error(&path, &error.to_string()),
    };
    if let Err(error) = db.mark_topology_stale_at_startup() {
        eprintln!("Could not mark cached shared topology for verification: {error}");
    }

    // T-000063: copy legacy PAT from old keyring service to new one. Idempotent;
    // only fires when new service has no entry yet.
    keyring_store::migrate_legacy_pat();

    let (startup, ready) = startup::Startup::pending();
    tauri::Builder::default()
        .manage(startup)
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .setup(move |app| {
            // B-000017 v5 (reverted v3+v4 set_icon override): comparing
            // against a sibling Tauri-2 + Svelte app (MySafeSpace) on the
            // same Win11 high-DPI display revealed that the default Tauri
            // window-icon path (NO programmatic set_icon) renders sharp
            // because Tauri/tao does pick the right frame from icon.ico's
            // multi-frame resource for each context (taskbar / alt-tab /
            // title). Earlier explicit set_icon attempts (v1=64×64 PNG,
            // v3=hub-spokes PNG, v4=square-frame PNG) forced a single RGBA
            // bitmap on every DPI context — Windows then downscaled with
            // poor filtering on non-integer ratios. Removing the override
            // restores multi-frame ICO behaviour for free.
            //
            // The original B-000010 comment claimed default Tauri picked
            // "the largest frame and downscaled it" — that was likely true
            // of an earlier tao version; current Tauri 2.x handles
            // multi-frame ICO correctly. icon.ico already has the right
            // frames (16/20/24/32/40/48/64/96/128/256, SDH-crop on small,
            // full logo on large) per the B-000010 rebuild — no changes
            // needed there.
            //
            // Does NOT affect the .exe file icon either way (still
            // multi-frame icon.ico via tauri-bundler's embedded resource).
            //
            // Generator + explored override variants left at
            // docs/superpowers/plans/2026-05-24-sdh-icon-v2.html for
            // history.
            startup::Startup::start(app.handle(), ready);
            startup::start_chronology_maintenance(app.handle());
            Ok(())
        })
        .manage(db)
        .invoke_handler(startup::ordered(tauri::generate_handler![
            // Projects
            commands::project::create_project,
            commands::project::list_projects,
            commands::project::list_shared_topology,
            commands::project::list_topology_evidence_requests,
            commands::project::submit_topology_evidence,
            commands::project::topology_publication_status,
            commands::remote_req::prepare_remote_req,
            commands::remote_req::remote_req_review_status,
            commands::remote_req::approve_remote_req,
            commands::remote_req::list_remote_req,
            commands::remote_req::confirm_remote_req,
            commands::remote_req::revoke_remote_req,
            commands::remote_req::publish_public_remote_req,
            commands::project::update_project,
            commands::project::delete_project,
            commands::project::set_project_auto_sync,
            // Repositories
            commands::repo::create_local_repository,
            commands::repo::upsert_repository,
            commands::repo::get_repo_shared_state,
            commands::repo::list_repo_shared_states,
            commands::repo::resolve_merge_with_local,
            commands::repo::force_insert_github_repo,
            commands::repo::assign_repository,
            commands::repo::reorder_project,
            commands::repo::reorder_repo,
            commands::repo::rebalance_repo_group,
            commands::repo::rebalance_projects,
            commands::repo::auto_sort_all,
            commands::repo::list_repos_by_project,
            commands::repo::list_all_repos,
            commands::repo::get_repository,
            commands::repo::get_repository_by_name,
            // PAT / Keyring
            commands::misc::store_pat,
            commands::misc::get_pat,
            commands::misc::delete_pat,
            // local_path
            commands::repo::set_repo_local_path,
            // F-000045: clone a repo that has no local folder
            commands::repo::clone_repo_to,
            commands::repo::update_repo_description,
            // Repo deletion (B-003)
            commands::repo::delete_repository,
            // F-000041: untrack gitignored files
            commands::repo::check_git_available_for_repo,
            commands::repo::list_gitignored_tracked,
            commands::repo::untrack_files,
            // Workspace scanner
            commands::repo::scan_workspace_for_repos,
            // File-based bugs
            commands::bug::read_bugs_from_file,
            commands::bug::write_bugs_to_file,
            // Bugs (v0.16.0, SQLite SoT)
            commands::bug::ensure_bugs_migrated,
            commands::bug::reconcile_bugs_for_repo,
            commands::bug::reconcile_all_projects,
            commands::bug::read_bugs_from_db,
            commands::bug::count_confirmed_bugs,
            commands::bug::create_bug,
            commands::bug::update_bug_fields,
            commands::bug::delete_bug,
            commands::bug::resolve_bug,
            commands::bug::reject_bug,
            commands::bug::reopen_bug,
            // Microservice connections
            commands::project::connect_microservice,
            commands::project::disconnect_microservice,
            commands::project::list_project_microservices,
            commands::project::list_microservice_projects,
            commands::project::list_parents_of_microservice,
            commands::project::update_project_type,
            commands::project::server_repo_of_microservice,
            // T-000191: peer links (InOutBox channel between equals)
            commands::repo::add_peer_link,
            commands::repo::remove_peer_link,
            commands::repo::list_peer_links,
            commands::repo::list_repo_peers,
            // Codex connections
            commands::project::connect_codex,
            commands::project::list_connected_codices,
            commands::project::list_codex_projects,
            // Settings
            commands::misc::get_setting,
            commands::misc::set_setting,
            // Stats / Graph
            commands::dashboard::get_repo_stats_summary,
            commands::dashboard::get_project_stats_summary,
            commands::dashboard::get_project_graph,
            // Dashboard v0.17.0
            commands::dashboard::read_dashboard,
            // Activity feed v0.19.0
            commands::dashboard::read_recent_activity,
            // Timeline v0.20.0
            commands::timeline::read_timeline,
            // Secret-push audit v1.8.0 (T-000135)
            commands::timeline::list_secret_push_events,
            // Requirements sync
            commands::sync::sync_global_claude_md,
            commands::sync::sync_project,
            commands::sync::finish_automatic_sync,
            commands::sync::probe_shared_repos,
            commands::sync::wait_for_repos,
            commands::sync::init_docs_for_repo,
            commands::sync::list_project_requirements,
            commands::sync::list_codex_edges,
            commands::sync::list_peer_channels,
            commands::sync::confirm_requirement,
            // Rename log (F-033)
            commands::sync::list_rename_history,
            commands::sync::list_renames_for_repo,
            // T-000137: per-repo auto-commit branch selector
            commands::sync::get_autocommit_branch,
            commands::sync::set_autocommit_branch,
            commands::sync::get_repo_current_branch,
            // F-000044: shared (contributor-mode) repos
            commands::shared::shared_mode_preflight,
            commands::shared::enable_shared_mode,
            commands::shared::fix_inoutbox_ignore,
            commands::shared::set_repo_share_specs,
            commands::shared::set_repo_rule_proposals_mode,
            commands::shared::set_shared_admin_verified,
            commands::shared::disable_shared_mode,
            commands::shared::approve_join_request,
            commands::shared::shared_chronology_status,
            commands::shared::list_shared_head_targets,
            commands::shared::submit_shared_heads,
            commands::shared::allow_public_sharing,
            commands::shared::accept_new_main_branch,
            commands::shared::merge_shared_upstream,
            commands::shared::list_join_requests,
            commands::shared::queued_join_approvals,
            commands::shared::get_repo_structure,
            commands::shared::shared_participants_activity,
            // Templates (0.6.0)
            commands::templates::list_template_languages,
            commands::templates::list_template_files,
            commands::templates::get_template_file,
            commands::templates::save_template_file,
            commands::templates::reset_template_file,
            commands::templates::take_startup_rules_report,
            commands::templates::list_rules,
            commands::templates::list_rule_events,
            commands::templates::get_rule_conflict,
            commands::templates::resolve_rule_conflict,
            commands::templates::remove_unknown_skill_marker,
            commands::rule_proposals::list_rule_proposals,
            commands::rule_proposals::list_rule_acceptances,
            commands::rule_proposals::withdraw_rule_proposal,
            commands::rule_proposals::decide_rule_proposal,
            commands::rule_proposals::rule_proposals_summary,
            commands::rule_proposals::refresh_rule_proposal_index,
            commands::rule_proposals::resolve_rule_acceptance_conflict,
            // Deploy (0.7.0 / v0.18.0 multi-env)
            commands::deploy::set_deploy_target,
            commands::deploy::get_repo_deploy_config,
            commands::deploy::set_repo_deploy_config,
            commands::deploy::render_deploy_files_for_env,
            commands::deploy::list_deploy_environments,
            commands::deploy::list_deploy_report,
            commands::deploy::export_deploy_report_csv,
            commands::deploy::get_deploy_environment,
            commands::deploy::create_deploy_environment,
            commands::deploy::clone_deploy_environment,
            commands::deploy::update_deploy_environment,
            commands::deploy::delete_deploy_environment,
            commands::deploy::reorder_deploy_environments,
            commands::deploy::list_deploy_secrets,
            commands::deploy::upsert_deploy_secret,
            commands::deploy::delete_deploy_secret,
            commands::deploy::ensure_deploy_secrets_populated,
            commands::deploy::register_repo_secret_in_deploys,
            commands::deploy::set_deploy_secret_value,
            commands::deploy::delete_deploy_secret_value,
            commands::deploy::get_deploy_secret_values,
            commands::deploy::read_repo_file,
            commands::misc::read_repo_files,
            commands::misc::self_update_supported,
            commands::misc::read_repo_todo,
            commands::misc::read_repo_done,
            commands::misc::parse_done_entries_in_period_cmd,
            commands::misc::write_deploy_files,
            commands::sync::sync_tasks_for_repo_cmd,
            commands::sync::read_tasks_from_db,
            commands::sync::read_done_from_db,
            commands::timeline::record_secret_event,
            commands::timeline::record_deploy_secret_event,
            // Secret bundles (v1.3.0)
            commands::deploy::list_secret_bundles,
            commands::deploy::create_secret_bundle,
            commands::deploy::rename_secret_bundle,
            commands::deploy::delete_secret_bundle,
            commands::deploy::upsert_bundle_item,
            commands::deploy::delete_bundle_item,
            commands::deploy::get_bundle_decrypted,
        ]))
        .run(context())
        .expect("error while running tauri application");
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// T-000249: all three branches of `apply_linux_webkit_env` in a single
    /// test — the env is process-global, so parallel tests touching the same
    /// variable would race.
    #[test]
    fn linux_dmabuf_env_semantics() {
        const KEY: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";
        std::env::remove_var(KEY);

        // Absent → we disable the renderer.
        super::apply_linux_webkit_env();
        assert_eq!(std::env::var(KEY).as_deref(), Ok("1"));

        // A user-set value is left alone.
        std::env::set_var(KEY, "yes");
        super::apply_linux_webkit_env();
        assert_eq!(std::env::var(KEY).as_deref(), Ok("yes"));

        // `=0` opts back into the renderer: the var must disappear entirely
        // (WebKit checks presence, not value).
        std::env::set_var(KEY, "0");
        super::apply_linux_webkit_env();
        assert!(std::env::var_os(KEY).is_none());
    }
}
