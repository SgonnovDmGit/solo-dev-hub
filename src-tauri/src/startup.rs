use crate::db::AppDb;
use crate::models::RulesRefresh;
use crate::{commands, sync};
use std::sync::{Arc, Mutex};
use tauri::{ipc::Invoke, AppHandle, Manager, Runtime};
use tokio::sync::watch;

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
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let result = tauri::async_runtime::spawn_blocking(move || {
                let db = app.state::<AppDb>();
                let home = dirs::home_dir().map(|h| h.join(".claude"));
                let mut report =
                    sync::deliver_rules_at_startup(&db, home.as_deref()).unwrap_or_default();
                commands::rule_proposals::sweep_rule_channels_at_startup(&db, &mut report);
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

/// Keep the pre-window ordering for operations that consume or mutate the
/// canon, binding or checkout. Navigation and DB snapshots do not need it.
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
                | "reset_template_file"
                | "list_rules"
                | "get_rule_conflict"
                | "resolve_rule_conflict"
                | "remove_unknown_skill_marker"
                | "list_rule_proposals"
                | "list_rule_acceptances"
                | "decide_rule_proposal"
                | "resolve_rule_acceptance_conflict"
                | "withdraw_rule_proposal"
                | "rule_proposals_summary"
                | "enable_shared_mode"
                | "disable_shared_mode"
                | "set_repo_rule_proposals_mode"
                | "approve_join_request"
                | "activate_chronology"
                | "merge_shared_upstream"
                | "accept_new_main_branch"
                | "set_repo_share_specs"
                | "set_repo_local_path"
                | "delete_repository"
                | "set_autocommit_branch"
                | "reconcile_all_projects"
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
