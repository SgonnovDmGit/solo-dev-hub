use crate::db::AppDb;
use crate::models::RulesRefresh;
use crate::{commands, sync};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{ipc::Invoke, AppHandle, Manager, Runtime};
use tokio::sync::{watch, Notify, Semaphore};

static CHRONOLOGY_WAKE: Notify = Notify::const_new();

pub(crate) fn wake_chronology() {
    sync::shared::quiet::forget_all();
    look_now();
}

pub(crate) fn wake_repo_chronology(repo_id: i64) {
    sync::shared::quiet::forget(repo_id);
    look_now();
}

/// GitHub shows new commits: start the pass without waiting for the timer.
pub(crate) fn look_now() {
    CHRONOLOGY_WAKE.notify_one();
}

/// Each worker spawns Git all the time; one per repository starved the rest of
/// the app on a portfolio of twenty (T-000347).
const CHRONOLOGY_SLOTS: usize = 3;

/// Project syncs the user is waiting for. Background checks let them finish.
static FOREGROUND_SYNCS: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct ForegroundSync;

impl ForegroundSync {
    pub(crate) fn start() -> Self {
        FOREGROUND_SYNCS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for ForegroundSync {
    fn drop(&mut self) {
        FOREGROUND_SYNCS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A background check is between two portions of a long history.
pub(crate) fn let_foreground_finish() {
    while FOREGROUND_SYNCS.load(Ordering::SeqCst) > 0 {
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Run `work` off the async threads once a slot is free, first come first served.
pub(super) async fn in_chronology_slot(
    slots: Arc<Semaphore>,
    work: impl FnOnce() + Send + 'static,
) {
    let Ok(_slot) = slots.acquire_owned().await else {
        return;
    };
    while FOREGROUND_SYNCS.load(Ordering::SeqCst) > 0 {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let _ = tauri::async_runtime::spawn_blocking(work).await;
}

type ChronologyWorkers = HashMap<i64, tauri::async_runtime::JoinHandle<()>>;

pub(super) fn dispatch_chronology(
    attempts: impl IntoIterator<Item = sync::shared::ChronologyAttempt>,
    workers: &mut ChronologyWorkers,
    mut start: impl FnMut(sync::shared::ChronologyAttempt) -> tauri::async_runtime::JoinHandle<()>,
) {
    workers.retain(|_, w| !w.inner().is_finished());
    for attempt in attempts {
        workers.entry(attempt.id).or_insert_with(|| start(attempt));
    }
}

/// Chronology is independent of both autosync settings and of rule delivery.
/// A portfolio tick only dispatches work; it never waits on a repo's Git scan.
pub(crate) fn start_chronology_maintenance(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut workers = ChronologyWorkers::new();
        let slots = Arc::new(Semaphore::new(CHRONOLOGY_SLOTS));
        let mut discovery: Option<tauri::async_runtime::JoinHandle<()>> = None;
        loop {
            let db = app.state::<AppDb>();
            let (known, probes): (Vec<_>, Vec<_>) = sync::shared::maintenance_candidates(&db)
                .into_iter()
                .partition(|attempt| attempt.known);
            let moved = known
                .into_iter()
                .filter(|attempt| !sync::shared::quiet::may_skip(&db, attempt));
            dispatch_chronology(moved, &mut workers, |attempt| {
                let app = app.clone();
                tauri::async_runtime::spawn(in_chronology_slot(slots.clone(), move || {
                    maintain_checkout(&app, attempt);
                }))
            });
            // Preserve the ordinary discovery path's serial probes.
            // A slow probe cannot occupy the known-shared workers.
            if !probes.is_empty() && discovery.as_ref().is_none_or(|w| w.inner().is_finished()) {
                let app = app.clone();
                discovery = Some(tauri::async_runtime::spawn_blocking(move || {
                    for attempt in probes {
                        maintain_checkout(&app, attempt);
                    }
                }));
            }
            // Slow/failed refs are polled even if the app receives no UI
            // events. Explicit lifecycle changes can wake the dispatcher.
            let _ = tokio::time::timeout(Duration::from_secs(30), CHRONOLOGY_WAKE.notified()).await;
        }
    });
}

fn maintain_checkout(app: &AppHandle, attempt: sync::shared::ChronologyAttempt) {
    use tauri::Emitter;
    let db = app.state::<AppDb>();
    let id = attempt.id;
    let enrollment = || {
        let state = db.get_shared_state(id).ok()?;
        let repo = db.get_repository(id).ok()?;
        Some((
            state.shared_role,
            state.shared_status,
            repo.project_id,
            repo.role,
        ))
    };
    let before = enrollment();
    let known = attempt.clone();
    let quiet = sync::shared::quiet::key(&db, &known);
    if let Ok(git) = crate::git_ops::shared_git() {
        if sync::shared::run_chronology_observed(&db, &git, attempt, &|repo_id| {
            let _ = app.emit("shared-owner-fetched", repo_id);
        }) {
            let _ = app.emit("shared-data-imported", id);
        }
        // Refresh the open card before a potentially slow project continuation.
        if before != enrollment() {
            let _ = app.emit("shared-enrollment-changed", id);
        }
        if sync::shared::resume_verified_projects(&db, id, dirs::home_dir()) {
            let _ = app.emit("shared-data-imported", id);
            commands::rule_proposals::schedule_index_refresh(app);
            commands::rule_proposals::schedule_pending_rule_deliveries(app);
        }
        sync::shared::quiet::settle(&db, &known, quiet);
    }
}

type Completion = Option<Result<(), String>>;

pub struct Startup {
    done: watch::Receiver<Completion>,
    report: Mutex<Option<RulesRefresh>>,
}

impl Startup {
    pub fn pending() -> (Self, watch::Sender<Completion>) {
        let (sender, done) = watch::channel(None);
        (
            Self {
                done,
                report: Mutex::new(None),
            },
            sender,
        )
    }

    pub fn start(app: &AppHandle, sender: watch::Sender<Completion>) {
        commands::rule_proposals::schedule_index_refresh(app);
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let result = tauri::async_runtime::spawn_blocking(move || {
                let db = app.state::<AppDb>();
                let home = dirs::home_dir().map(|h| h.join(".claude"));
                let report = sync::deliver_rules_at_startup(&db, home.as_deref(), |report| {
                    commands::rule_proposals::sweep_rule_channels_at_startup(&db, report);
                    commands::rule_proposals::schedule_pending_rule_deliveries(&app);
                    commands::rule_proposals::schedule_auto_decisions(&app);
                })
                .unwrap_or_default();
                for issue in &report.errors {
                    eprintln!("Warning: rule delivery at startup: {}", issue);
                }
                *app.state::<Startup>().report.lock().unwrap() =
                    Some(report).filter(|r| !r.is_quiet());
            })
            .await
            .map_err(|e| format!("startup rule delivery failed: {e}"));
            sender.send_replace(Some(result));
        });
    }

    pub async fn take_report(&self) -> Result<Option<RulesRefresh>, String> {
        wait(self.done.clone()).await?;
        Ok(self.report.lock().unwrap().take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    #[test]
    fn early_report_waits_and_a_reload_cannot_replay_it() {
        let (startup, tx) = Startup::pending();
        let mut early = Box::pin(startup.take_report());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(early.as_mut().poll(&mut cx), Poll::Pending));
        let report = RulesRefresh {
            taken: vec!["approved edit".into()],
            ..Default::default()
        };
        *startup.report.lock().unwrap() = Some(report);
        tx.send_replace(Some(Ok(())));
        assert_eq!(
            tauri::async_runtime::block_on(early)
                .unwrap()
                .unwrap()
                .taken,
            ["approved edit"]
        );
        assert!(tauri::async_runtime::block_on(startup.take_report())
            .unwrap()
            .is_none());
    }

    #[test]
    fn background_checks_share_three_slots_and_wait_for_a_manual_sync() {
        tauri::async_runtime::block_on(async {
            let slots = Arc::new(Semaphore::new(CHRONOLOGY_SLOTS));
            let running = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let done = Arc::new(AtomicUsize::new(0));
            let manual = ForegroundSync::start();
            let jobs: Vec<_> = (0..20)
                .map(|_| {
                    let (running, peak, done) = (running.clone(), peak.clone(), done.clone());
                    tauri::async_runtime::spawn(in_chronology_slot(slots.clone(), move || {
                        peak.fetch_max(
                            running.fetch_add(1, Ordering::SeqCst) + 1,
                            Ordering::SeqCst,
                        );
                        std::thread::sleep(Duration::from_millis(5));
                        running.fetch_sub(1, Ordering::SeqCst);
                        done.fetch_add(1, Ordering::SeqCst);
                    }))
                })
                .collect();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(done.load(Ordering::SeqCst), 0, "the user's sync goes first");
            drop(manual);
            for job in jobs {
                job.await.unwrap();
            }
            assert_eq!(done.load(Ordering::SeqCst), 20);
            assert!(peak.load(Ordering::SeqCst) <= CHRONOLOGY_SLOTS);
        });
    }

    #[test]
    fn chronology_dispatches_the_ready_repo_while_the_first_worker_is_still_busy() {
        let db = AppDb::new(":memory:".into()).unwrap();
        db.set_setting("github_login", "owner").unwrap();
        db.set_setting("auto_sync_enabled", "false").unwrap();
        let project = db.create_project("shared", None, "standard").unwrap();
        db.set_project_auto_sync(project.id, false).unwrap();
        let bind = |name| {
            let repo = db
                .upsert_repository(name, None, None, None, None, None)
                .unwrap();
            db.assign_repository(repo.id, Some(project.id), Some("server"))
                .unwrap();
            db.set_repo_local_path(repo.id, Some(name)).unwrap();
            db.set_shared_mode(repo.id, true).unwrap();
            repo.id
        };
        let busy = bind("owner/aaa");
        let ready = bind("owner/zzz");
        tauri::async_runtime::block_on(async {
            let (release, parked) = tokio::sync::oneshot::channel::<()>();
            let (signal, complete) = tokio::sync::oneshot::channel();
            let mut parked = Some(parked);
            let mut signal = Some(signal);
            let mut workers = ChronologyWorkers::new();
            dispatch_chronology(
                sync::shared::maintenance_candidates(&db),
                &mut workers,
                |attempt| {
                    if attempt.id == busy {
                        let wait = parked.take().unwrap();
                        tauri::async_runtime::spawn(async {
                            let _ = wait.await;
                        })
                    } else {
                        assert_eq!(attempt.id, ready);
                        let signal = signal.take().unwrap();
                        tauri::async_runtime::spawn(async {
                            let _ = signal.send(());
                        })
                    }
                },
            );
            tokio::time::timeout(Duration::from_secs(5), complete)
                .await
                .unwrap()
                .unwrap();
            assert!(!workers[&busy].inner().is_finished());
            release.send(()).unwrap();
            workers.remove(&busy).unwrap().await.unwrap();
            workers.remove(&ready).unwrap().await.unwrap();
        });
    }
}

async fn wait(mut done: watch::Receiver<Completion>) -> Result<(), String> {
    loop {
        if let Some(result) = done.borrow_and_update().as_ref() {
            return result.clone();
        }
        done.changed()
            .await
            .map_err(|_| "startup worker stopped".to_string())?;
    }
}

/// Keep the ordering for commands that depend on completed rule delivery.
/// Rules browsing, local reset and document reconciliation do not.
pub fn ordered<R: Runtime>(
    handler: impl Fn(Invoke<R>) -> bool + Send + Sync + 'static,
) -> impl Fn(Invoke<R>) -> bool + Send + Sync {
    let handler = Arc::new(handler);
    move |invoke| {
        let depends = matches!(
            invoke.message.command(),
            "sync_project"
                | "probe_shared_repos"
                | "sync_global_claude_md"
                | "init_docs_for_repo"
                | "list_template_languages"
                | "list_template_files"
                | "get_template_file"
                | "save_template_file"
                | "get_rule_conflict"
                | "resolve_rule_conflict"
                | "remove_unknown_skill_marker"
                | "resolve_rule_acceptance_conflict"
                | "withdraw_rule_proposal"
                | "enable_shared_mode"
                | "disable_shared_mode"
                | "set_repo_rule_proposals_mode"
                | "approve_join_request"
                | "change_shared_member"
                | "merge_shared_upstream"
                | "accept_new_main_branch"
                | "set_repo_share_specs"
                | "set_repo_local_path"
                | "delete_repository"
                | "set_autocommit_branch"
        );
        if !depends {
            return handler(invoke);
        }
        let done = invoke.message.state_ref().get::<Startup>().done.clone();
        if matches!(done.borrow().as_ref(), Some(Ok(()))) {
            return handler(invoke);
        }
        let handler = handler.clone();
        tauri::async_runtime::spawn(async move {
            match wait(done).await {
                Ok(()) => {
                    handler(invoke);
                }
                Err(e) => invoke.resolver.reject(e),
            }
        });
        true
    }
}
