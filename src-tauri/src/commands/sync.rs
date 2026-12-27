use crate::db::AppDb;
use crate::git_ops::{self, GitBinary};
use crate::git_sync;
use crate::models::*;
use crate::sync;
use crate::sync::edit_clocks::{read_worktree_file, value_hash, ClockEntry, MAX_BYTES};
use crate::sync::requirements::{local_legacy_dirs, ReqName};
use crate::sync::shared::inoutbox::{self, Snapshot};
use crate::sync::shared_structure as ss;
use chrono;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use tauri::{Emitter, State};

// ── Requirements sync commands ───────────────────────────────────────────────

/// One request only. Never carry proof across a sync, login or binding change.
type StatusCache = BTreeMap<i64, Rc<StatusSource>>;

struct StatusSource {
    shared: bool,
    published: Option<Snapshot>,
    changes: Option<BTreeSet<String>>,
    writer_head: OnceCell<Option<String>>,
}

fn status_source(db: &AppDb, cache: &mut StatusCache, repo: &Repository) -> Rc<StatusSource> {
    cache
        .entry(repo.id)
        .or_insert_with(|| {
            let shared = sync::local_req_closure::is_shared(Some(db), repo);
            let root = Path::new(repo.local_path.as_deref().unwrap_or_default());
            let git = shared.then(git_ops::cached_git).flatten();
            let published = git
                .as_ref()
                .and_then(|git| inoutbox::snapshot(db, git, repo, root).ok());
            let changes = published
                .as_ref()
                .and_then(|s| local_changes(git.as_ref()?, root, s).ok());
            Rc::new(StatusSource {
                shared,
                published,
                changes,
                writer_head: OnceCell::new(),
            })
        })
        .clone()
}

/// A clean older checkout is not an edit. Include staged, untracked (even
/// ignored) and locally committed changes that have not reached origin.
fn local_changes(git: &GitBinary, root: &Path, s: &Snapshot) -> Result<BTreeSet<String>, String> {
    let mut paths = BTreeSet::new();
    let mut collect = |args: &[&str], skip: usize| -> Result<(), String> {
        let output = git_sync::run_ok(git, root, args)?;
        for entry in output.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let path = std::str::from_utf8(entry.get(skip..).ok_or("invalid Git status")?)
                .map_err(|e| e.to_string())?;
            paths.insert(path.to_owned());
        }
        Ok(())
    };
    collect(
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignored",
            "--",
            "docs/InOutBox",
        ],
        3,
    )?;
    if let Some(tip) = git_ops::current_branch(git, root)?.and_then(|b| s.tips.get(&b)) {
        collect(
            &[
                "diff",
                "--no-renames",
                "--name-only",
                "-z",
                &format!("{tip}...HEAD"),
                "--",
                "docs/InOutBox",
            ],
            0,
        )?;
    }
    Ok(paths)
}

/// Read the roster at the pinned owner tip, never the checkout fallback.
fn writer_head(db: &AppDb, repo: &Repository, root: &Path, s: &Snapshot) -> Option<String> {
    let git = &git_ops::cached_git()?;
    s.recheck(db, git, repo, root).ok()?;
    if !s.writable(git, root) || !git_ops::commit_state_safe(git, root).ok()? {
        return None;
    }
    git_sync::rev_parse(git, root, "HEAD").ok()?
}

/// File identities for one logical folder. A draft remains visible, but
/// never becomes a delivery or confirmation by agreeing with another draft.
#[derive(Default)]
struct StatusFolder {
    dir: String,
    files: BTreeMap<String, String>,
    drafts: BTreeSet<String>,
    held: BTreeSet<String>,
    unknown: bool,
}

impl StatusFolder {
    fn load(root: &Path, dir: &Path, source: &StatusSource) -> Self {
        let Ok(rel) = dir.strip_prefix(root) else {
            return Self {
                unknown: true,
                ..Default::default()
            };
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let mut view = Self {
            dir: rel,
            ..Default::default()
        };
        if !std::fs::symlink_metadata(root).is_ok_and(|m| m.is_dir())
            || view
                .dir
                .split('/')
                .any(|c| matches!(c, "" | "." | "..") || c.contains(':'))
        {
            view.unknown = true;
            return view;
        }
        let prefix = format!("{}/", view.dir);
        if let Some(s) = &source.published {
            for (path, bytes) in &s.files {
                if let Some(file) = path.strip_prefix(&prefix) {
                    view.files.insert(file.into(), value_hash(bytes));
                }
            }
            for path in &s.held {
                if path == &view.dir || view.dir.starts_with(&format!("{path}/")) {
                    view.unknown = true;
                } else if let Some(file) = path.strip_prefix(&prefix) {
                    view.held.insert(file.into());
                }
            }
            if let Some(changes) = &source.changes {
                for path in changes {
                    if let Some(file) = path.strip_prefix(&prefix) {
                        view.drafts.insert(file.into());
                    }
                }
            } else {
                view.unknown = true;
            }
        } else {
            view.unknown = source.shared;
            if read_status_dir(root, &view.dir, "", &mut view.files).is_err() {
                view.unknown = true;
            }
        }
        view
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.dir)
    }

    fn names(&self) -> BTreeSet<&str> {
        self.files
            .keys()
            .chain(&self.drafts)
            .chain(&self.held)
            .map(String::as_str)
            .collect()
    }

    fn body_count(&self) -> usize {
        self.names()
            .into_iter()
            .filter(|n| {
                !n.contains('/')
                    && n.ends_with(".md")
                    && ![".impl.md", ".done.md", ".ack.md", ".response.md"]
                        .iter()
                        .any(|suffix| n.ends_with(suffix))
            })
            .count()
    }

    fn settled(&self) -> bool {
        !self.unknown && self.held.is_empty() && self.drafts.is_empty()
    }

    fn matches(&self, other: &Self) -> bool {
        self.settled() && other.settled() && self.files == other.files
    }
}

fn unique_lane(db: &AppDb, a: &Repository, b: &Repository) -> bool {
    let distinct = |host: &Repository, peer: &Repository| {
        let name = peer.canonical_folder_name();
        if name.is_empty()
            || name.contains(['/', '\\', ':'])
            || matches!(name.as_str(), "." | "..")
            || !inoutbox::allows_address(db, host, &name)
        {
            return false;
        }
        let (Ok(peers), Ok(vertical)) = (
            db.peers_of_repo(host.id),
            db.vertical_inoutbox_neighbors(host.id),
        ) else {
            return false;
        };
        peers.into_iter().chain(vertical).all(|other| {
            other.id == peer.id || !other.canonical_folder_name().eq_ignore_ascii_case(&name)
        })
    };
    a.id != b.id
        && a.local_path != b.local_path
        && distinct(a, b)
        && distinct(b, a)
        && sync::center_lane_conflict(db, a, b).is_none()
}

/// No following links and no partial directory treated as a verified empty one.
fn read_status_dir(
    root: &Path,
    dir: &str,
    prefix: &str,
    files: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let mut path = root.to_path_buf();
    for part in dir.split('/') {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            _ => return Err("not a channel directory".into()),
        }
    }
    for entry in std::fs::read_dir(path).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "invalid filename")?;
        let key = format!("{prefix}{name}");
        let rel = format!("{dir}/{name}");
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            read_status_dir(root, &rel, &format!("{key}/"), files)?;
        } else {
            let bytes =
                read_worktree_file(root, &rel, Some(MAX_BYTES))?.ok_or("channel changed")?;
            files.insert(key, value_hash(&bytes));
        }
    }
    Ok(())
}

#[derive(serde::Serialize)]
pub struct SyncGlobalClaudeResult {
    path: String,
    synced_at: String,
    /// T-000207: what the rule refresh found — the button renders
    /// `~/.claude/skills/`, so it collects pending hand-backs first.
    rules: RulesRefresh,
}

/// Async because the rule refresh scans every repo in the portfolio and, after
/// an uptake, renders into all of them — not work for the UI thread.
#[tauri::command(async)]
pub fn sync_global_claude_md(db: State<AppDb>) -> Result<SyncGlobalClaudeResult, String> {
    let home = dirs::home_dir().ok_or("Cannot determine home directory")?;
    sync_global_claude_md_in(&db, &home)
}

/// The body of `sync_global_claude_md`, with the home directory injected so a
/// test can run it against a sandbox instead of the real `~/.claude/`.
fn sync_global_claude_md_in(db: &AppDb, home: &Path) -> Result<SyncGlobalClaudeResult, String> {
    let claude_path = home.join(".claude").join("CLAUDE.md");
    sync::update_claude_md_global(db, &claude_path)?;
    // T-000207: through `refresh_rules`, so hand-backs pending anywhere in the
    // portfolio are collected before `~/.claude/skills/` is rendered over.
    let rules = sync::refresh_rules(
        db,
        Some(&home.join(".claude")),
        sync::RenderScope::Global,
        None,
    );
    let now = chrono::Utc::now().to_rfc3339();
    db.set_setting("ai_rules_last_sync_at", &now)
        .map_err(|e| e.to_string())?;
    Ok(SyncGlobalClaudeResult {
        path: claude_path.display().to_string(),
        synced_at: now,
        rules,
    })
}

/// Init skeletons for a single repo — F-016 manual trigger.
/// Copies-if-missing: docs/todo.md, docs/bug-reports.md; section-merges .gitignore + .gitattributes.
/// Returns list of filenames actually created (empty list = all already exist).
// T-000207: async — the rule refresh scans the whole portfolio and, after an
// uptake, renders into every repo; not work for the UI thread.
#[tauri::command(async)]
pub fn init_docs_for_repo(db: State<AppDb>, repo_id: i64) -> Result<InitDocsOutcome, String> {
    init_docs_for_repo_in(&db, dirs::home_dir(), repo_id)
}

/// The body of `init_docs_for_repo`, with the home directory injected so a test
/// can run it against a sandbox instead of the real `~/.claude/`.
fn init_docs_for_repo_in(
    db: &AppDb,
    home: Option<std::path::PathBuf>,
    repo_id: i64,
) -> Result<InitDocsOutcome, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let path = repo
        .local_path
        .as_deref()
        .ok_or_else(|| "Repository has no local_path".to_string())?;
    let base = Path::new(path);
    sync::ensure_root_exists(base)?;

    let todo_template = db
        .get_template_file("_global", "todo.md.tmpl")
        .map_err(|e| e.to_string())?
        .map(|t| t.content)
        .unwrap_or_default();
    let bug_reports_template = db
        .get_template_file("_global", "bug-reports.md.tmpl")
        .map_err(|e| e.to_string())?
        .map(|t| t.content)
        .unwrap_or_default();
    let gitignore_template = db
        .get_template_file("_global", ".gitignore.tmpl")
        .map_err(|e| e.to_string())?
        .map(|t| t.content)
        .unwrap_or_default();
    let gitattributes_template = db
        .get_template_file("_global", ".gitattributes.tmpl")
        .map_err(|e| e.to_string())?
        .map(|t| t.content)
        .unwrap_or_default();

    let mut updated = Vec::new();
    if sync::copy_doc_skeleton_if_missing(&todo_template, base, "todo.md")? {
        updated.push("docs/todo.md".to_string());
    }
    if sync::copy_doc_skeleton_if_missing(&bug_reports_template, base, "bug-reports.md")? {
        updated.push("docs/bug-reports.md".to_string());
    }
    // F-000044: a shared repo renders both blocks for sharing (same as the sync).
    // T-000243: the same effective `share_specs` policy the sync pass uses —
    // the owner's stored setting, the owner's published flag for a helper.
    // T-000243 review (second pass): a helper resolves the policy from the
    // SAME authoritative discovery the sync runs (`render_structure_of`) —
    // reading only the work tree let a stale copy supply the policy after
    // phase A had refused a malformed remote one. The guard spans the policy
    // read AND the `.gitignore` write (an old-ON render must not land after
    // an OFF save or overwrite a newer OFF render), and a refused structure
    // errors the command instead of writing a guessed-on `.gitignore`. A repo
    // that is not shared resolves no policy at all.
    // T-000243 review (fifteenth pass): the guard precedes the membership
    // read for EVERY repo — `is_shared_repo` is lifecycle state a disable /
    // enable moves under the same guard, so reading it first let a stale
    // render keep `shared = true` after the repo left shared mode. Both
    // managed-block writes stay inside the one hold.
    let policy = sync::shared::specs_policy_guard(repo_id);
    let _policy = policy.lock().unwrap();
    // T-000243 review (sixteenth pass): re-read the binding under the guard
    // — a repath that landed since `base` was captured makes the managed
    // writes below target a detached checkout.
    let binding_fresh = db
        .get_repository(repo_id)
        .map(|r| r.local_path.as_deref() == Some(path))
        .unwrap_or(false);
    let shared = binding_fresh && sync::shared::is_shared_repo(db, repo_id);
    if shared {
        // No git binary on the machine: no discovery is possible. The
        // owner's policy needs none (its database row answers); a helper's
        // render is REFUSED rather than answered from a work-tree copy that
        // may carry a stale ON (T-000243 review, fourth pass).
        let git = crate::git_ops::cached_git();
        let structure = sync::shared::render_structure_opt(db, git.as_ref(), &repo)?;
        let share_specs = sync::shared::effective_share_specs(db, &repo, structure.as_ref())?;
        let rendered = sync::shared::gitignore_template_for(&gitignore_template, true, share_specs);
        if sync::sync_gitignore_section(&rendered, base)? {
            updated.push(".gitignore (section)".to_string());
        }
        // Test rendezvous: fires while the guard is still held, right after
        // the write (see `render_write_probe`).
        #[cfg(test)]
        sync::shared::render_write_probe(repo_id, base);
    } else if binding_fresh {
        let rendered = sync::shared::gitignore_template_for(&gitignore_template, false, true);
        if sync::sync_gitignore_section(&rendered, base)? {
            updated.push(".gitignore (section)".to_string());
        }
    }
    if binding_fresh {
        let gitattributes_template =
            sync::shared::gitattributes_template_for(&gitattributes_template, shared);
        if sync::sync_gitattributes_section(&gitattributes_template, base)? {
            updated.push(".gitattributes (section)".to_string());
        }
    }
    drop(_policy);
    drop(policy);
    // App-owned files (project.md + CLAUDE.md section) — always overwritten when
    // the repo is attached to a project. Orphan repos (project_id=None) skip this
    // since project-context wouldn't render meaningfully.
    // T-000207: through `refresh_rules`, so a hand-back pending in this repo —
    // or anywhere else in the portfolio — is collected before the render
    // overwrites it. Failures are reported in `rules.errors`, not fatal.
    let claude_dir = home.map(|h| h.join(".claude"));
    let rules = sync::refresh_rules(
        db,
        claude_dir.as_deref(),
        sync::RenderScope::Repo(base, Some(repo.id)),
        None,
    );
    updated.push("docs/sdh_skills/".to_string());
    if let Some(pid) = repo.project_id {
        sync::generate_project_md(db, pid, base)?;
        updated.push("docs/project.md".to_string());
        let shared_block = sync::shared_block_for(db, &repo, None);
        sync::update_claude_md_section(
            db,
            Some(pid),
            repo.role.as_deref(),
            &shared_block,
            &base.join("CLAUDE.md"),
        )?;
        updated.push("CLAUDE.md (section)".to_string());
    } else {
        // M6 review-fix: surface that the repo is orphan and the app-owned
        // files were intentionally skipped. Without this entry the success
        // toast lists what was actually written, leaving the user wondering
        // why project.md / CLAUDE.md weren't updated.
        updated.push("(project.md + CLAUDE.md skipped — repo has no project assigned)".to_string());
    }
    Ok(InitDocsOutcome { updated, rules })
}

// T-000154: runs off the main thread. `run_project_sync` does heavy synchronous
// work — per-repo skeleton writes plus the portfolio-wide auto-commit block that
// spawns many `git` subprocesses (check-ignore + add + diff + commit per repo).
// As a plain `#[tauri::command]` it executed on the Tauri main/UI thread, so the
// WebView froze for the whole run — perceived as periodic short hangs whenever
// the background auto-sync timer fired. `(async)` on the sync fn offloads it to a
// worker thread (AppDb is Send+Sync, its lock is taken per-method, not held
// across the run), keeping the UI responsive during sync.
#[tauri::command(async)]
pub fn sync_project(
    app: tauri::AppHandle,
    db: State<AppDb>,
    project_id: i64,
    focus_repo: Option<i64>,
    automatic: Option<bool>,
) -> Result<SyncResult, String> {
    let automatic = automatic.unwrap_or(false);
    let _foreground = (!automatic).then(crate::startup::ForegroundSync::start);
    let result =
        sync::run_project_sync_observed(&db, project_id, focus_repo, automatic, &|observation| {
            match observation {
                sync::ProjectSyncObservation::Stage(stage) => {
                    if let Some(repo_id) = focus_repo {
                        let _ = app.emit("repo-sync-stage", (repo_id, stage));
                    }
                }
                sync::ProjectSyncObservation::OwnerFetched(repo_id) => {
                    let _ = app.emit("shared-owner-fetched", repo_id);
                }
            }
        });
    if !automatic {
        schedule_rule_work(&app);
    }
    result
}

/// Closes a run of automatic project syncs: the portfolio-wide work they share
/// is done once instead of after each project (T-000347).
#[tauri::command(async)]
pub fn finish_automatic_sync(app: tauri::AppHandle, db: State<AppDb>) -> SyncResult {
    let result = sync::commit_synced_files(&db);
    schedule_rule_work(&app);
    result
}

fn schedule_rule_work(app: &tauri::AppHandle) {
    crate::commands::rule_proposals::schedule_index_refresh(app);
    crate::commands::rule_proposals::schedule_pending_rule_deliveries(app);
    crate::commands::rule_proposals::schedule_auto_decisions(app);
}

/// Contributor mode: probe the role-less repos for a shared structure and run
/// the sync of every project they land in. Git + network, so off the UI thread.
#[tauri::command(async)]
pub fn probe_shared_repos(
    app: tauri::AppHandle,
    db: State<AppDb>,
    repo_id: Option<i64>,
) -> Result<SyncResult, String> {
    let result = sync::probe_shared_repos(&db, repo_id);
    schedule_rule_work(&app);
    result
}

/// T-000334: returns once every repo in `ids` has been free at least once, so
/// the frontend can repeat a sync that skipped them. One guard at a time, let go
/// at once: the wait never holds up another sync.
#[tauri::command]
pub async fn wait_for_repos(ids: Vec<i64>) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || wait_until_free(&ids))
        .await
        .map_err(|e| e.to_string())
}

fn wait_until_free(ids: &[i64]) {
    for &id in ids {
        let guard = sync::shared::specs_policy_guard(id);
        drop(guard.lock().unwrap_or_else(|p| p.into_inner()));
    }
}

struct LaneStatus<'a> {
    repo: &'a Repository,
    source: Rc<StatusSource>,
    folder: StatusFolder,
}

impl<'a> LaneStatus<'a> {
    fn new(repo: &'a Repository, source: &Rc<StatusSource>, dir: PathBuf) -> Self {
        let root = Path::new(repo.local_path.as_deref().expect("local channel"));
        Self {
            repo,
            source: source.clone(),
            folder: StatusFolder::load(root, &dir, source),
        }
    }

    fn root(&self) -> &Path {
        Path::new(self.repo.local_path.as_deref().expect("local channel"))
    }

    fn clock(&self, file: &str) -> Option<&ClockEntry> {
        let path = self.folder.path(file);
        let s = self.source.published.as_ref()?;
        let clock = s.clocks.get(&path)?;
        (!clock.del && Some(&clock.h) == self.folder.files.get(file)).then_some(clock)
    }

    fn binding(&self, files: &[String; 3]) -> serde_json::Value {
        serde_json::json!([
            self.repo.id,
            self.repo.github_id,
            self.repo.github_name,
            self.repo.project_id,
            self.repo.role,
            self.repo.local_path,
            self.folder.dir,
            self.source.shared,
            self.source.published.as_ref().map(|s| &s.tips),
            sync::shared::lifecycle_generation(self.repo.id, self.root()),
            files
                .each_ref()
                .map(|f| (self.folder.files.get(f), self.clock(f))),
        ])
    }

    fn current(&self, db: &AppDb) -> bool {
        if !self.source.shared {
            return true;
        }
        self.source.published.as_ref().is_some_and(|s| {
            git_ops::cached_git()
                .is_some_and(|git| s.recheck(db, &git, self.repo, self.root()).is_ok())
        })
    }

    fn reply_proven(&self, db: &AppDb, inbox: &Self, body: &str, answer: &str) -> bool {
        if inbox.source.shared {
            let Some(bytes) = inbox
                .source
                .published
                .as_ref()
                .and_then(|s| s.files.get(&inbox.folder.path(body)))
            else {
                return false;
            };
            return self.folder.files.get(body) == inbox.folder.files.get(body)
                && sync::reply_proof::verified(
                    db,
                    self.repo,
                    inbox.repo,
                    body,
                    bytes,
                    self.clock(body),
                    inbox.clock(body),
                    inbox.clock(answer),
                    false,
                );
        }
        let Some(clock) = self.clock(body) else {
            return false;
        };
        let Ok(bytes) =
            read_worktree_file(inbox.root(), &inbox.folder.path(answer), Some(MAX_BYTES))
        else {
            return false;
        };
        if bytes.as_deref().map(value_hash).as_ref() != inbox.folder.files.get(answer) {
            return false;
        }
        sync::local_req_closure::check_reply(
            db,
            self.repo,
            inbox.repo,
            &inbox.folder.path(body),
            &sync::local_req_closure::reply_revision(clock),
            bytes.as_deref(),
        )
        .unwrap_or(false)
    }

    fn delivered(&self, db: &AppDb, inbox: &Self) -> bool {
        if !self.source.shared && !inbox.source.shared {
            return self.folder.matches(&inbox.folder);
        }
        self.folder.matches(&inbox.folder)
            && self.folder.files.keys().all(|file| {
                let Some(stem) = file.strip_suffix(".response.md") else {
                    return true;
                };
                let body = format!("{stem}.md");
                ReqName::parse(&body).is_none()
                    || (self.folder.files.contains_key(&body)
                        && self.reply_proven(db, inbox, &body, file))
            })
    }

    fn writer(&self, db: &AppDb, body: &str) -> bool {
        if self.source.shared {
            let head = self.source.writer_head.get_or_init(|| {
                writer_head(db, self.repo, self.root(), self.source.published.as_ref()?)
            });
            return head.as_ref().is_some_and(|head| {
                git_ops::cached_git().is_some_and(|git| self.committed(&git, head, body))
            });
        }
        self.repo.github_name.as_deref().is_none_or(|slug| {
            db.github_login().is_some_and(|login| {
                ss::can_enable_shared(slug, &login, &ss::AdminVerified::load(db))
            })
        })
    }

    fn committed(&self, git: &GitBinary, tip: &str, file: &str) -> bool {
        let path = self.folder.path(file);
        git_sync::show_file_capped(git, self.root(), tip, &path, MAX_BYTES as u64)
            .ok()
            .flatten()
            .is_some_and(|b| Some(&value_hash(&b)) == self.folder.files.get(file))
    }

    fn authored_marker(&self, db: &AppDb, body: &str, marker: &str) -> bool {
        if !self.folder.files.contains_key(marker) || !self.folder.files.contains_key(body) {
            return false;
        }
        let Some(git) = git_ops::cached_git() else {
            return false;
        };
        let bound = |tip: &str| {
            self.committed(&git, tip, body)
                && self.committed(&git, tip, marker)
                && sync::shared::authored_req_marker(
                    &git,
                    self.root(),
                    tip,
                    &self.folder.path(body),
                    &self.folder.path(marker),
                )
                .is_ok_and(|proof| proof.is_some())
        };
        if let Some(s) = &self.source.published {
            return s.tips.values().any(|tip| bound(tip));
        }
        !self.source.shared
            && self.writer(db, body)
            && git_sync::rev_parse(&git, self.root(), "HEAD")
                .ok()
                .flatten()
                .is_some_and(|head| bound(&head))
    }
}

/// Read the folders of one pair without its repository guards: the screen
/// must not wait for a sync, nor report a busy checkout as undelivered.
/// The first two lanes stand for the two sides. Refs that moved before the
/// recheck get one fresh read; the flags say which sides are proven current.
fn read_lanes<'a, const N: usize>(
    db: &AppDb,
    sources: &mut StatusCache,
    read: impl Fn(&mut StatusCache) -> [LaneStatus<'a>; N],
) -> ([LaneStatus<'a>; N], [bool; 2]) {
    let check = |sources: &mut StatusCache| {
        let lanes = read(sources);
        #[cfg(test)]
        status_probe::fire();
        let current = [lanes[0].current(db), lanes[1].current(db)];
        (lanes, current)
    };
    let (lanes, current) = check(sources);
    let mut moved = false;
    for (side, current) in lanes.iter().zip(current) {
        if !current && side.source.published.is_some() {
            sources.remove(&side.repo.id);
            moved = true;
        }
    }
    if moved {
        check(sources)
    } else {
        (lanes, current)
    }
}

/// Runs a test's step between the read of a pair and its recheck.
#[cfg(test)]
pub(crate) mod status_probe {
    use std::cell::RefCell;

    thread_local! {
        static PROBE: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    }

    pub(crate) fn set(probe: Option<Box<dyn FnMut()>>) {
        PROBE.with(|p| *p.borrow_mut() = probe);
    }

    pub(super) fn fire() {
        PROBE.with(|p| {
            if let Some(probe) = p.borrow_mut().as_mut() {
                probe();
            }
        });
    }
}

/// Project the exact same ordered delivery for the direct and reverse
/// screens. Nothing from a sender's response replica proves a shared reply.
fn requirement_rows(
    db: &AppDb,
    sources: &mut StatusCache,
    sender: &Repository,
    recipient: &Repository,
    reverse: bool,
) -> Vec<RequirementInfo> {
    let (Some(src), Some(dst)) = (
        sender.local_path.as_deref(),
        recipient.local_path.as_deref(),
    ) else {
        return Vec::new();
    };
    if sync::topology::remote_req::assigned(db, sender, recipient) {
        return Vec::new();
    }
    let (src, dst) = (Path::new(src), Path::new(dst));
    let ([mut a, mut b], current) = read_lanes(db, sources, |sources| {
        let source = status_source(db, sources, sender);
        let target = status_source(db, sources, recipient);
        let outbox = sync::outbox_dir(src, &recipient.canonical_folder_name());
        let inbox = sync::inbox_dir(dst, &sender.canonical_folder_name());
        [
            LaneStatus::new(sender, &source, outbox),
            LaneStatus::new(recipient, &target, inbox),
        ]
    });
    let shared = a.source.shared || b.source.shared;
    // Legacy residue is still live on ordinary pairs. It cannot establish
    // delivery or replace a winner of the published lane.
    if let Some((old_out, old_in)) = local_legacy_dirs(sender, recipient) {
        for (side, dir) in [(&mut a, old_out), (&mut b, old_in)] {
            let old = StatusFolder::load(side.root(), &dir, &side.source);
            if !shared {
                side.folder.unknown |= old.unknown;
                for (file, hash) in old.files {
                    side.folder.files.entry(file).or_insert(hash);
                }
            } else if !side.source.shared {
                for file in old.files.keys() {
                    if !side.folder.files.contains_key(file) {
                        side.folder.drafts.insert(file.clone());
                    }
                }
            }
        }
    }
    let mut names = a.folder.names();
    names.extend(b.folder.names());
    let verified = current == [true; 2]
        && !a.folder.unknown
        && !b.folder.unknown
        && unique_lane(db, sender, recipient);
    let mut rows = Vec::new();
    for name in names.into_iter().filter_map(ReqName::parse) {
        let files = name.files();
        let [body, answer, marker] = &files;
        let clean = |side: &LaneStatus<'_>, f: &str| {
            !side.folder.held.contains(f) && !side.folder.drafts.contains(f)
        };
        let settled = verified && files.iter().all(|f| clean(&a, f) && clean(&b, f));
        let delivered = b.folder.files.get(body).is_some_and(|hash| {
            !shared
                || (verified
                    && clean(&a, body)
                    && clean(&b, body)
                    && a.folder.files.get(body) == Some(hash))
        });
        let responded = if !shared {
            a.folder.files.contains_key(answer) || b.folder.files.contains_key(answer)
        } else if !delivered || !clean(&b, answer) {
            false
        } else {
            a.reply_proven(db, &b, body, answer)
        };
        let has_impl = if shared {
            current[0] && a.authored_marker(db, body, marker)
        } else {
            a.folder.files.contains_key(marker)
        };
        let can_confirm = settled && responded && (!shared || a.writer(db, body));
        let expected_revision = can_confirm.then(|| {
            let key = serde_json::json!([
                db.github_login(),
                body,
                a.source.writer_head.get(),
                a.binding(&files),
                b.binding(&files)
            ]);
            value_hash(key.to_string().as_bytes())
        });
        rows.push(RequirementInfo {
            filename: body.clone(),
            direction: if sender.role.as_deref() == Some("server") {
                "server_to_microservice"
            } else {
                "client_to_server"
            }
            .into(),
            status: if shared && !verified {
                "unverified"
            } else if responded {
                "responded"
            } else if delivered {
                "sent"
            } else {
                "new"
            }
            .into(),
            source_repo: sender.display_name(),
            target_repo: recipient.display_name(),
            source_repo_id: sender.id,
            target_repo_id: recipient.id,
            expected_revision,
            is_reverse_lookup: reverse,
            has_impl,
        });
    }
    rows
}

#[tauri::command(async)]
pub fn list_project_requirements(
    db: State<AppDb>,
    project_id: i64,
) -> Result<Vec<RequirementInfo>, String> {
    project_requirements_for(&db, project_id)
}

pub(crate) fn project_requirements_for(
    db: &AppDb,
    project_id: i64,
) -> Result<Vec<RequirementInfo>, String> {
    let mut sources = StatusCache::new();
    let all_repos = db
        .list_repos_by_project(Some(project_id))
        .map_err(|e| e.to_string())?;
    let microservice_ids = db
        .list_project_microservices(project_id)
        .map_err(|e| e.to_string())?;

    let server = all_repos
        .iter()
        .find(|r| r.role.as_deref() == Some("server"));
    let clients: Vec<&Repository> = all_repos
        .iter()
        .filter(|r| {
            matches!(
                r.role.as_deref(),
                Some("client") | Some("admin_client") | Some("test_client")
            )
        })
        .collect();
    // F-012: resolve microservice-projects and their single server-repos.
    let mut ms_entries: Vec<(String, Repository)> = vec![]; // (ms-project name, server-repo)
    for ms_project_id in &microservice_ids {
        let Ok(ms_project) = db.get_project(*ms_project_id) else {
            continue;
        };
        let Ok(ms_server_repo) = db.server_repo_of_microservice(*ms_project_id) else {
            continue;
        };
        ms_entries.push((ms_project.name, ms_server_repo));
    }

    let mut result: Vec<RequirementInfo> = vec![];

    if let Some(srv) = server {
        if let Some(ref srv_path) = srv.local_path {
            let srv_base = Path::new(srv_path);

            // Client → Server requirements
            for client in &clients {
                if let Some(ref client_path) = client.local_path {
                    let client_base = Path::new(client_path);
                    result.extend(requirement_rows(db, &mut sources, client, srv, false));

                    // Show api.md + handlers.md sync status (server → client, docs/server-api/)
                    for (name, src_filename) in
                        [("api.md", "api.md"), ("handlers.md", "handlers.md")]
                    {
                        let srv_file = srv_base.join("docs").join(src_filename);
                        if !srv_file.exists() {
                            continue;
                        }
                        let client_file = client_base
                            .join("docs")
                            .join("server-api")
                            .join(src_filename);
                        let status = if !client_file.exists() {
                            "new".to_string()
                        } else {
                            let src = std::fs::read(&srv_file).unwrap_or_default();
                            let dst = std::fs::read(&client_file).unwrap_or_default();
                            if src == dst {
                                "sent".to_string()
                            } else {
                                "new".to_string()
                            }
                        };
                        result.push(RequirementInfo {
                            filename: name.to_string(),
                            direction: "server_to_client".to_string(),
                            status,
                            source_repo: srv.display_name().clone(),
                            target_repo: client.display_name().clone(),
                            source_repo_id: srv.id,
                            target_repo_id: client.id,
                            expected_revision: None,
                            is_reverse_lookup: false,
                            has_impl: false,
                        });
                    }
                }
            }

            // F-012: Server → Microservice requirements
            for (ms_name, ms_server_repo) in &ms_entries {
                if let Some(ref ms_path) = ms_server_repo.local_path {
                    let ms_base = Path::new(ms_path);
                    result.extend(requirement_rows(
                        db,
                        &mut sources,
                        srv,
                        ms_server_repo,
                        false,
                    ));

                    // 0.9.0: Microservice → Parent server — api.md + handlers.md
                    for (filename, direction) in [
                        ("api.md", "microservice_to_server_api"),
                        ("handlers.md", "microservice_to_server_handlers"),
                    ] {
                        let ms_src = ms_base.join("docs").join(filename);
                        if !ms_src.exists() {
                            continue;
                        }
                        let parent_dst = srv_base
                            .join("docs")
                            .join("microservice-api")
                            .join(ms_name)
                            .join(filename);
                        let status = if !parent_dst.exists() {
                            "new".to_string()
                        } else {
                            let src = std::fs::read(&ms_src).unwrap_or_default();
                            let dst = std::fs::read(&parent_dst).unwrap_or_default();
                            if src == dst {
                                "sent".to_string()
                            } else {
                                "new".to_string()
                            }
                        };
                        result.push(RequirementInfo {
                            filename: filename.to_string(),
                            direction: direction.to_string(),
                            status,
                            source_repo: ms_server_repo.display_name().clone(),
                            target_repo: srv.display_name().clone(),
                            source_repo_id: ms_server_repo.id,
                            target_repo_id: srv.id,
                            expected_revision: None,
                            is_reverse_lookup: false,
                            has_impl: false,
                        });
                    }
                }
            }
        }
    }

    // B-000018: reverse view, same ordered endpoints and writer checks.
    let current_project = db.get_project(project_id).map_err(|e| e.to_string())?;
    if current_project.project_type == "microservice" {
        if let Some(ms_server) = server {
            if let Some(ref ms_local) = ms_server.local_path {
                let ms_base = Path::new(ms_local);
                let parents = db
                    .list_parents_of_microservice(project_id)
                    .map_err(|e| e.to_string())?;

                for parent_project in &parents {
                    let Ok(parent_repos) = db.list_repos_by_project(Some(parent_project.id)) else {
                        continue;
                    };
                    let Some(parent_server) = parent_repos
                        .iter()
                        .find(|r| r.role.as_deref() == Some("server"))
                    else {
                        continue;
                    };
                    let Some(ref parent_local) = parent_server.local_path else {
                        continue;
                    };
                    let parent_base = Path::new(parent_local);
                    result.extend(requirement_rows(
                        db,
                        &mut sources,
                        parent_server,
                        ms_server,
                        true,
                    ));

                    // ms api.md / handlers.md going to each parent
                    for (filename, direction) in [
                        ("api.md", "microservice_to_server_api"),
                        ("handlers.md", "microservice_to_server_handlers"),
                    ] {
                        let ms_src = ms_base.join("docs").join(filename);
                        if !ms_src.exists() {
                            continue;
                        }
                        let parent_dst = parent_base
                            .join("docs")
                            .join("microservice-api")
                            .join(&current_project.name)
                            .join(filename);
                        let status = if !parent_dst.exists() {
                            "new".to_string()
                        } else {
                            let src = std::fs::read(&ms_src).unwrap_or_default();
                            let dst = std::fs::read(&parent_dst).unwrap_or_default();
                            if src == dst {
                                "sent".to_string()
                            } else {
                                "new".to_string()
                            }
                        };
                        result.push(RequirementInfo {
                            filename: filename.to_string(),
                            direction: direction.to_string(),
                            status,
                            source_repo: ms_server.display_name().clone(),
                            target_repo: parent_server.display_name().clone(),
                            source_repo_id: ms_server.id,
                            target_repo_id: parent_server.id,
                            expected_revision: None,
                            is_reverse_lookup: true,
                            has_impl: false,
                        });
                    }
                }
            }
        }
    }

    Ok(result)
}

// ── Codex broadcast edges (T-000173) ─────────────────────────────────────────

/// T-000193: peer channels (InOutBox) touching this project — one row per
/// (repo of this project, peer) pair, with folder counts and a sync badge.
/// Every pair is an explicit link, so every row can be unlinked.
#[tauri::command(async)]
pub fn list_peer_channels(
    db: State<AppDb>,
    project_id: i64,
) -> Result<Vec<PeerChannelInfo>, String> {
    peer_channels_for(&db, project_id)
}

/// Body factored out so it can be exercised without a live `State<AppDb>`.
pub(crate) fn peer_channels_for(
    db: &AppDb,
    project_id: i64,
) -> Result<Vec<PeerChannelInfo>, String> {
    let mut sources = StatusCache::new();
    let repos = db
        .list_repos_by_project(Some(project_id))
        .map_err(|e| e.to_string())?;
    let mut out: Vec<PeerChannelInfo> = Vec::new();

    for me in &repos {
        for peer_repo in db.peers_of_repo(me.id).unwrap_or_default() {
            let peer_repo = &peer_repo;
            let peer_name = peer_repo.canonical_folder_name();
            let peer_project = peer_repo
                .project_id
                .and_then(|pid| db.get_project(pid).ok())
                .map(|p| p.name)
                .unwrap_or_default();

            let mut info = PeerChannelInfo {
                self_repo_id: me.id,
                peer_repo_id: peer_repo.id,
                self_repo: me.display_name(),
                peer_repo: peer_repo.display_name(),
                peer_project,
                role: me.role.clone().unwrap_or_default(),
                folder: format!("docs/{}/…/{}/", sync::INOUTBOX_DIR, peer_name),
                status: "unresolved".to_string(),
                ..Default::default()
            };

            if let (Some(my_local), Some(peer_local)) =
                (me.local_path.as_deref(), peer_repo.local_path.as_deref())
            {
                let my_base = std::path::Path::new(my_local);
                let peer_base = std::path::Path::new(peer_local);
                let my_name = me.canonical_folder_name();

                let (lanes, current) = read_lanes(db, &mut sources, |sources| {
                    let a = status_source(db, sources, me);
                    let b = status_source(db, sources, peer_repo);
                    [
                        LaneStatus::new(me, &a, sync::outbox_dir(my_base, &peer_name)),
                        LaneStatus::new(peer_repo, &b, sync::outbox_dir(peer_base, &my_name)),
                        LaneStatus::new(me, &a, sync::inbox_dir(my_base, &peer_name)),
                        LaneStatus::new(peer_repo, &b, sync::inbox_dir(peer_base, &my_name)),
                        LaneStatus::new(me, &a, sync::pact_dir(my_base, &peer_name)),
                        LaneStatus::new(peer_repo, &b, sync::pact_dir(peer_base, &my_name)),
                    ]
                });
                let known = lanes.iter().all(|lane| !lane.folder.unknown);
                let [my_out, peer_out, my_in, peer_in, my_pact, peer_pact] = lanes;

                info.outbox_count = my_out.folder.body_count();
                info.inbox_count = my_in.folder.body_count();
                info.pact_count = my_pact.folder.body_count();

                // T-000190: per-pair `registry/<peer>.md` plus the frozen
                // legacy ledger aliases — presence only, the agent owns bytes.
                info.registry_present = sync::registry_present(my_base, &peer_name);

                if my_base.is_dir() && peer_base.is_dir() {
                    let shared = my_out.source.shared || peer_out.source.shared;
                    let lane = unique_lane(db, me, peer_repo);
                    let synced = lane
                        && current == [true; 2]
                        && my_pact.folder.matches(&peer_pact.folder)
                        && my_out.delivered(db, &peer_in)
                        && peer_out.delivered(db, &my_in);
                    info.status = if shared && !(lane && current == [true; 2] && known) {
                        "unverified"
                    } else if synced {
                        "synced"
                    } else {
                        "pending"
                    }
                    .to_string();
                }
            }
            out.push(info);
        }
    }
    Ok(out)
}

/// Codex BROADCAST edges for a project — separate from REQ pairs. Shows which
/// codex svod is delivered to which consumer repo, on which lane, to what inbox,
/// with a file count. Covers both directions: this project's incoming codices
/// and (if it IS a codex) its outgoing consumers.
#[tauri::command(async)]
pub fn list_codex_edges(db: State<AppDb>, project_id: i64) -> Result<Vec<CodexEdgeInfo>, String> {
    codex_edges_for(&db, project_id)
}

/// Command body factored out so it can be exercised in unit tests without a
/// live `State<AppDb>` (which a `#[tauri::command]` fn requires).
fn codex_edges_for(db: &AppDb, project_id: i64) -> Result<Vec<CodexEdgeInfo>, String> {
    let project = db.get_project(project_id).map_err(|e| e.to_string())?;
    let lanes = ["server", "admin_client"];
    let mut edges: Vec<CodexEdgeInfo> = Vec::new();

    // Incoming: this project consumes connected codices.
    for codex_id in db.list_connected_codices(project_id).unwrap_or_default() {
        let Ok(codex) = db.get_project(codex_id) else {
            continue;
        };
        for lane in lanes {
            let Ok(consumer_repo) = db.repo_of_project_with_role(project_id, lane) else {
                continue;
            };
            let Ok(codex_repo) = db.repo_of_project_with_role(codex_id, lane) else {
                continue;
            };
            let source_dir = codex_source_dir(db, &codex_repo);
            let file_count = source_dir
                .as_deref()
                .map(sync::count_files_recursive)
                .unwrap_or(0);
            let status = codex_edge_status(source_dir.as_deref(), &consumer_repo, &codex.name);
            edges.push(CodexEdgeInfo {
                codex_name: codex.name.clone(),
                consumer_name: project.name.clone(),
                lane: lane.to_string(),
                source_repo: codex_repo.display_name(),
                target_repo: consumer_repo.display_name(),
                inbox: format!("docs/codex/{}/", codex.name),
                file_count,
                direction: "incoming".to_string(),
                status,
            });
        }
    }

    // Outgoing: this project IS a codex → its consumers.
    if project.project_type == "codex" {
        for consumer in db
            .list_parents_of_microservice(project_id)
            .unwrap_or_default()
        {
            for lane in lanes {
                let Ok(codex_repo) = db.repo_of_project_with_role(project_id, lane) else {
                    continue;
                };
                let Ok(consumer_repo) = db.repo_of_project_with_role(consumer.id, lane) else {
                    continue;
                };
                let source_dir = codex_source_dir(db, &codex_repo);
                let file_count = source_dir
                    .as_deref()
                    .map(sync::count_files_recursive)
                    .unwrap_or(0);
                let status =
                    codex_edge_status(source_dir.as_deref(), &consumer_repo, &project.name);
                edges.push(CodexEdgeInfo {
                    codex_name: project.name.clone(),
                    consumer_name: consumer.name.clone(),
                    lane: lane.to_string(),
                    source_repo: codex_repo.display_name(),
                    target_repo: consumer_repo.display_name(),
                    inbox: format!("docs/codex/{}/", project.name),
                    file_count,
                    direction: "outgoing".to_string(),
                    status,
                });
            }
        }
    }

    Ok(edges)
}

/// Resolve a codex repo's configured source folder (practices by default) on disk.
/// None if the repo has no local_path.
fn codex_source_dir(db: &AppDb, codex_repo: &Repository) -> Option<std::path::PathBuf> {
    let local = codex_repo.local_path.as_deref()?;
    let source = db
        .codex_source_path_for_repo(codex_repo.id)
        .unwrap_or_else(|_| "practices".to_string());
    Some(std::path::Path::new(local).join(source))
}

/// Broadcast edge status: "synced" if the consumer's inbox already mirrors the
/// codex source folder exactly, else "pending" (not yet delivered or stale).
fn codex_edge_status(
    source_dir: Option<&std::path::Path>,
    consumer_repo: &Repository,
    codex_name: &str,
) -> String {
    let (Some(src), Some(consumer_local)) = (source_dir, consumer_repo.local_path.as_deref())
    else {
        return "pending".to_string();
    };
    let inbox = std::path::Path::new(consumer_local)
        .join("docs")
        .join("codex")
        .join(codex_name);
    if sync::dirs_in_sync(src, &inbox) {
        "synced".to_string()
    } else {
        "pending".to_string()
    }
}

#[tauri::command(async)]
pub fn confirm_requirement(
    db: State<AppDb>,
    project_id: i64,
    filename: String,
    source_repo_id: i64,
    target_repo_id: i64,
    expected_revision: String,
) -> Result<sync::local_req_closure::ConfirmOutcome, String> {
    confirm_row(
        &db,
        project_id,
        &filename,
        source_repo_id,
        target_repo_id,
        &expected_revision,
    )
}

fn confirm_row(
    db: &AppDb,
    project_id: i64,
    filename: &str,
    source_repo_id: i64,
    target_repo_id: i64,
    expected_revision: &str,
) -> Result<sync::local_req_closure::ConfirmOutcome, String> {
    // Both IDs are needed: a basename is not an endpoint. Either project's
    // screen may show the pair; the shared closure service separately checks
    // that this install is operating the sender's writer checkout.
    let source_repo = db
        .get_repository(source_repo_id)
        .map_err(|e| e.to_string())?;
    let target_repo = db
        .get_repository(target_repo_id)
        .map_err(|e| e.to_string())?;
    {
        let src = source_repo.project_id;
        let dst = target_repo.project_id;
        let matches_current_view = src == Some(project_id) || dst == Some(project_id);
        let hierarchy = match (
            src,
            dst,
            source_repo.role.as_deref(),
            target_repo.role.as_deref(),
        ) {
            (Some(s), Some(d), Some("client" | "admin_client" | "test_client"), Some("server")) => {
                s == d
                    && db
                        .server_repo_of_microservice(d)
                        .is_ok_and(|r| r.id == target_repo_id)
            }
            (Some(s), Some(d), Some("server"), Some("server")) => {
                db.list_project_microservices(s)
                    .map_err(|e| e.to_string())?
                    .contains(&d)
                    && db
                        .server_repo_of_microservice(s)
                        .is_ok_and(|r| r.id == source_repo_id)
                    && db
                        .server_repo_of_microservice(d)
                        .is_ok_and(|r| r.id == target_repo_id)
            }
            _ => false,
        };
        if !matches_current_view || !hierarchy {
            return Err("no matching local REQ route for this confirmation".into());
        }
    }
    sync::local_req_closure::confirm_checked(db, &source_repo, &target_repo, filename, || {
        let rows = requirement_rows(
            db,
            &mut StatusCache::new(),
            &source_repo,
            &target_repo,
            false,
        );
        if !rows.iter().any(|row| {
            row.filename == filename && row.expected_revision.as_deref() == Some(expected_revision)
        }) {
            return Err("REQ revision or writer changed; refresh before confirming".into());
        }
        Ok(())
    })
}

// ── Rename log (F-033) ────────────────────────────────────────────────────────

#[tauri::command(async)]
pub fn list_rename_history(db: State<AppDb>) -> Result<Vec<RepoRename>, String> {
    db.list_all_renames().map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn list_renames_for_repo(db: State<AppDb>, repo_id: i64) -> Result<Vec<RepoRename>, String> {
    db.list_renames_for_repo(repo_id).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::skills::test_support::hand_back_edit;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn make_db() -> AppDb {
        AppDb::new(PathBuf::from(":memory:")).unwrap()
    }

    #[test]
    fn wait_for_repos_returns_only_after_the_release() {
        use std::time::Duration;
        let db = make_db();
        let tmp = TempDir::new().unwrap();
        let [free, busy] = ["free", "busy"].map(|name| {
            let path = tmp.path().join(name);
            let repo = db
                .insert_local_repository(path.to_str().unwrap(), name, None, None)
                .unwrap();
            db.bump_repo_id(repo.id)
        });
        let guard = sync::shared::specs_policy_guard(busy);
        let hold = guard.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tauri::async_runtime::block_on(wait_for_repos(vec![free, busy])).unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        let first = sync::shared::specs_policy_guard(free);
        assert!(first.try_lock().is_ok(), "only one repo is held at a time");
        drop(hold);
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the wait ends with the release");
    }

    #[test]
    fn req_status_rechecks_the_row_not_a_display_name_or_an_old_reply() {
        let db = make_db();
        let tmp = TempDir::new().unwrap();
        let p = db.create_project("P", None, "standard").unwrap();
        let other = db.create_project("Other", None, "standard").unwrap();
        let insert = |folder: &str, project: i64, role: &str| {
            let path = tmp.path().join(folder);
            fs::create_dir_all(&path).unwrap();
            db.insert_local_repository(path.to_str().unwrap(), role, Some(project), Some(role))
                .unwrap()
        };
        let srv = insert("s", p.id, "server");
        let a = insert("a", other.id, "client");
        let b = insert("b", p.id, "client");
        let name = "REQ-1.md";
        let rows = || project_requirements_for(&db, p.id).unwrap();
        for folder in ["a", "b"] {
            let out = sync::outbox_dir(&tmp.path().join(folder), "server");
            fs::create_dir_all(&out).unwrap();
            fs::write(out.join(name), folder).unwrap();
            fs::write(out.join("REQ-1.response.md"), "ok").unwrap();
        }
        let before = rows();
        assert_eq!(before.len(), 1);
        let row = before.iter().find(|r| r.source_repo_id == b.id).unwrap();
        assert_eq!(row.target_repo_id, srv.id);
        let token = row.expected_revision.as_deref().unwrap();
        let confirm = |source| confirm_row(&db, p.id, name, source, srv.id, token);
        assert!(confirm(a.id).is_err());
        let out = sync::outbox_dir(&tmp.path().join("b"), "server");
        fs::write(out.join(name), "new body").unwrap();
        assert!(confirm(b.id).is_err());
        assert!(out.join(name).exists());
        let next = rows().remove(0).expected_revision.unwrap();
        fs::write(out.join("REQ-1.response.md"), "updated").unwrap();
        assert!(confirm_row(&db, p.id, name, b.id, srv.id, &next).is_err());
        let fresh = rows().remove(0).expected_revision.unwrap();
        confirm_row(&db, p.id, name, b.id, srv.id, &fresh).unwrap();
        assert!(!out.join(name).exists());
        assert!(sync::outbox_dir(&tmp.path().join("a"), "server")
            .join(name)
            .exists());
    }

    #[test]
    fn req_status_unverified_shared_disk_never_grants_confirmation() {
        let db = make_db();
        let tmp = TempDir::new().unwrap();
        let p = db.create_project("P", None, "standard").unwrap();
        for (dir, role) in [("a", "client"), ("b", "server")] {
            let root = tmp.path().join(dir);
            fs::create_dir_all(&root).unwrap();
            db.insert_local_repository(root.to_str().unwrap(), dir, Some(p.id), Some(role))
                .unwrap();
        }
        let out = sync::outbox_dir(&tmp.path().join("a"), "b");
        let inbox = sync::inbox_dir(&tmp.path().join("b"), "a");
        fs::create_dir_all(&out).unwrap();
        fs::create_dir_all(&inbox).unwrap();
        fs::write(inbox.join("REQ-1.md"), "A").unwrap();
        fs::write(inbox.join("REQ-1.response.md"), "old reply").unwrap();
        let rows = || project_requirements_for(&db, p.id).unwrap();
        assert_eq!(rows()[0].status, "responded"); // ordinary inbox-only lookup
        fs::write(out.join("REQ-1.md"), "B").unwrap();
        fs::write(out.join("REQ-1.impl.md"), "").unwrap();
        fs::create_dir_all(tmp.path().join("a/.sdh")).unwrap();
        fs::write(tmp.path().join("a/.sdh/project.json"), "{}").unwrap();
        let row = &rows()[0];
        assert_eq!(row.status, "unverified");
        assert!(!row.has_impl);
        assert!(row.expected_revision.is_none());
    }

    #[test]
    fn req_status_peer_counts_only_bodies_and_checks_nested_deliveries() {
        let db = make_db();
        let tmp = TempDir::new().unwrap();
        let mut pair = Vec::new();
        for name in ["alpha", "beta"] {
            let p = db.create_project(name, None, "standard").unwrap();
            let root = tmp.path().join(name);
            fs::create_dir_all(&root).unwrap();
            let r = db
                .insert_local_repository(root.to_str().unwrap(), name, Some(p.id), Some("server"))
                .unwrap();
            pair.push((p.id, r.id, root));
        }
        db.add_peer_link(pair[0].1, pair[1].1).unwrap();
        let read = || peer_channels_for(&db, pair[0].0).unwrap().remove(0);
        assert_eq!(read().status, "synced");
        for dir in [
            sync::outbox_dir(&pair[0].2, "beta"),
            sync::inbox_dir(&pair[1].2, "alpha"),
        ] {
            fs::create_dir_all(dir.join("nested")).unwrap();
            for f in [
                "REQ-1.md",
                "REQ-1.response.md",
                "NOTE-1.md",
                "NOTE-1.done.md",
                "nested/file.md",
            ] {
                fs::write(dir.join(f), f).unwrap();
            }
        }
        assert_eq!(read().outbox_count, 2);
        assert_eq!(read().status, "synced");
        fs::write(
            sync::outbox_dir(&pair[0].2, "beta").join("nested/file.md"),
            "new",
        )
        .unwrap();
        assert_eq!(read().status, "pending");
        fs::create_dir_all(pair[1].2.join(".sdh")).unwrap();
        fs::write(pair[1].2.join(".sdh/project.json"), "{}").unwrap();
        assert_eq!(read().status, "unverified");
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn req_status_published_marker_and_peer_ignore_an_older_clean_sender() {
        use crate::sync::edit_clocks::{ProtocolFile, PROTOCOL_PATH, RECOVERED_CHRONOLOGY_VERSION};
        use crate::sync::shared::test_support::{g, two_installs, write};
        let fx = two_installs();
        let (db, dir) = (&fx.main_db, &fx.main_dir);
        let sender = db.get_repository(fx.main_repo).unwrap();
        let project = sender.project_id.unwrap();
        db.set_shared_mode(sender.id, true).unwrap();
        db.set_shared_role(sender.id, Some("main")).unwrap();
        let structure = ss::build_structure(db, sender.id, "Owner", None).unwrap();
        ss::write_structure_if_changed(dir, &structure).unwrap();
        let version = format!("{{\"app_version\":\"{}\"}}\n", env!("CARGO_PKG_VERSION"));
        write(dir, ".sdh/app-versions/owner.json", &version);
        g(dir, &["add", "-A"]);
        g(dir, &["commit", "-qm", "enroll"]);
        let protocol = ProtocolFile {
            chronology: RECOVERED_CHRONOLOGY_VERSION,
            activated_at: "2025-01-01T00:01:00Z".into(),
            baseline_commit: g(dir, &["rev-parse", "HEAD"]),
            disputed_reqs: None,
        };
        write(
            dir,
            PROTOCOL_PATH,
            &serde_json::to_string(&protocol).unwrap(),
        );
        g(dir, &["add", PROTOCOL_PATH]);
        let author = format!("{} <{}>", sync::SDH_COMMIT_NAME, sync::SDH_COMMIT_EMAIL);
        g(
            dir,
            &[
                "commit",
                "-qm",
                "chore(sdh-sync): activate UTC chronology",
                "-m",
                "SDH-Participant: Owner",
                "--author",
                &author,
            ],
        );
        let peer_root = TempDir::new().unwrap();
        let peer_project = db.create_project("Peer", None, "standard").unwrap();
        let peer = db
            .insert_local_repository(
                peer_root.path().to_str().unwrap(),
                "peer",
                Some(peer_project.id),
                Some("server"),
            )
            .unwrap();
        let peer = db.get_repository(db.bump_repo_id(peer.id)).unwrap();
        db.add_peer_link(sender.id, peer.id).unwrap();
        write(dir, "docs/InOutBox/outbox/peer/NOTE-1.md", "delivered");
        write(dir, "docs/InOutBox/outbox/ms/REQ-1.md", "published");
        write(dir, "docs/InOutBox/outbox/ms/REQ-1.impl.md", "");
        g(dir, &["add", "-A"]);
        g(dir, &["commit", "-qm", "author"]);
        g(dir, &["update-ref", "refs/remotes/origin/dev", "HEAD"]);
        g(dir, &["switch", "-q", "master"]);
        write(
            peer_root.path(),
            "docs/InOutBox/inbox/api/NOTE-1.md",
            "delivered",
        );
        let info = peer_channels_for(db, project).unwrap().remove(0);
        assert_eq!(info.status, "synced");
        assert_eq!(info.outbox_count, 1);
        let ms_root = TempDir::new().unwrap();
        let ms_project = db.create_project("MS", None, "microservice").unwrap();
        let ms = db
            .insert_local_repository(
                ms_root.path().to_str().unwrap(),
                "ms",
                Some(ms_project.id),
                Some("server"),
            )
            .unwrap();
        let ms = db.get_repository(db.bump_repo_id(ms.id)).unwrap();
        db.connect_microservice(project, ms_project.id).unwrap();
        let read = || {
            project_requirements_for(db, ms_project.id)
                .unwrap()
                .remove(0)
        };
        let inbox_body = "docs/InOutBox/inbox/api/REQ-1.md";
        let inbox_reply = "docs/InOutBox/inbox/api/REQ-1.response.md";
        write(ms_root.path(), inbox_body, "published");
        write(ms_root.path(), inbox_reply, "unproven");
        let row = read();
        assert!(row.has_impl);
        assert!(row.is_reverse_lookup);
        assert_eq!(row.status, "sent");
        assert!(row.expected_revision.is_none());
        let key = format!(
            "inoutbox_reply/v1/{}/{}/{}",
            sender.id,
            ms.id,
            value_hash(inbox_body.as_bytes())
        );
        assert!(db.get_setting(&key).unwrap().is_none());
        // Only delivery, not the status read above, can anchor a transition.
        let snapshot =
            inoutbox::snapshot(db, &git_ops::cached_git().unwrap(), &sender, dir).unwrap();
        let revision = sync::local_req_closure::reply_revision(
            &snapshot.clocks["docs/InOutBox/outbox/ms/REQ-1.md"],
        );
        assert!(!sync::local_req_closure::observe_reply(
            db,
            &sender,
            &ms,
            inbox_body,
            &revision,
            Some(b"unproven"),
            false,
        )
        .unwrap());
        let baseline = db.get_setting(&key).unwrap().unwrap();
        write(ms_root.path(), inbox_reply, "changed");
        let row = read();
        assert_eq!(row.status, "responded");
        assert!(row.expected_revision.is_none()); // not the writer branch
        g(dir, &["switch", "-q", "dev"]);
        assert!(read().expected_revision.is_some());
        assert_eq!(db.get_setting(&key).unwrap().unwrap(), baseline);
    }

    /// T-000207: init docs re-renders one repo's copies. A hand-back pending
    /// there -- or anywhere else in the portfolio -- is collected first.
    #[test]
    fn test_init_docs_collects_before_it_renders() {
        let db_dir = TempDir::new().unwrap();
        let db = AppDb::new(db_dir.path().join("test.db")).unwrap();
        crate::template_seeder::seed_bundled_templates(&db).unwrap();
        let home = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let repo = db
            .insert_local_repository(&target.path().to_string_lossy(), "target", None, None)
            .unwrap();
        db.insert_local_repository(&elsewhere.path().to_string_lossy(), "elsewhere", None, None)
            .unwrap();
        let mut edits = Vec::new();
        for (dir, name) in [(&target, "sdh-debugging"), (&elsewhere, "sdh-retro")] {
            crate::sync::render_skills_to_repo(&db, dir.path()).unwrap();
            let edited = hand_back_edit(dir.path(), name);
            edits.push((dir.path().to_path_buf(), name, edited));
        }

        let outcome = init_docs_for_repo_in(&db, Some(home.path().to_path_buf()), repo.id).unwrap();
        assert_eq!(
            outcome.rules.taken,
            vec!["sdh-debugging".to_string(), "sdh-retro".to_string()]
        );

        for (dir, name, edited) in &edits {
            let skills = dir.join("docs").join("sdh_skills");
            assert_eq!(
                db.get_template_file("_global", &format!("skill.{}.md.tmpl", name))
                    .unwrap()
                    .unwrap()
                    .content,
                *edited,
                "{} became the rule",
                name
            );
            assert_eq!(
                fs::read_to_string(skills.join(format!("{}.md", name))).unwrap(),
                *edited
            );
            assert!(!skills.join(format!("{}.md.approved", name)).exists());
        }
    }

    /// T-000243 review (second pass): the standalone init-docs render takes
    /// the same per-repo policy guard as the sync, and holds it THROUGH the
    /// `.gitignore` write — the probe fires right after the write and the
    /// guard is still held there, so a specs save (or a phase B policy
    /// section) cannot interleave between the policy read and the write.
    #[test]
    fn test_init_docs_holds_the_policy_guard_through_the_write() {
        let db = make_db();
        let dir = TempDir::new().unwrap();
        let repo = db
            .insert_local_repository(dir.path().to_string_lossy().as_ref(), "render", None, None)
            .unwrap();
        let repo_id = repo.id;
        db.set_shared_mode(repo_id, true).unwrap();
        db.set_shared_role(repo_id, Some("main")).unwrap();
        // The owner opts out: the render must keep the specs folder ignored.
        db.set_repo_share_specs(repo_id, false).unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
        crate::sync::shared::install_render_write_probe(
            repo_id,
            dir.path(),
            entered_tx,
            release_rx,
        );
        let home = TempDir::new().unwrap();
        let init = std::thread::spawn(move || {
            init_docs_for_repo_in(&db, Some(home.path().to_path_buf()), repo_id).unwrap()
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the render probe never fired: the render did not run");
        assert!(
            crate::sync::shared::specs_policy_guard(repo_id)
                .try_lock()
                .is_err(),
            "the guard must still be held AFTER the .gitignore write"
        );
        release_tx.send(1).unwrap();
        init.join().unwrap();
        let text = fs::read_to_string(dir.path().join(".gitignore")).unwrap();
        assert!(
            text.contains("docs/superpowers/"),
            "the OFF render keeps the specs folder ignored:\n{}",
            text
        );
    }

    /// T-000243 review (second pass): the standalone init-docs path resolves a
    /// helper's policy through the same authoritative discovery as the sync
    /// (`render_structure_of`) — a malformed remote copy refuses the whole
    /// render (the command errors) instead of falling back to the stale
    /// work-tree copy and writing a shared-ON `.gitignore`.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn test_init_docs_refuses_the_render_when_the_structure_is_refused() {
        use crate::sync::shared::test_support::{g, two_installs, write};
        let fx = two_installs();
        fx.make_participant();
        // The owner's authoritative copy on the dev branch goes bad; the
        // helper's work tree still holds the previous valid (default-ON) copy.
        write(&fx.main_dir, ".sdh/project.json", "{ not json at all");
        g(&fx.main_dir, &["add", ".sdh"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "break the structure"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        // The standalone button does not fetch; the corrupted ref must be in
        // the helper's remote-tracking view, as the last sync left it.
        g(&fx.helper_dir, &["fetch", "-q", "origin"]);

        let home = TempDir::new().unwrap();
        let err = init_docs_for_repo_in(
            &fx.helper_db,
            Some(home.path().to_path_buf()),
            fx.helper_repo,
        )
        .unwrap_err();
        assert!(err.contains("invalid JSON"), "{}", err);
        assert!(
            !fx.helper_dir.join(".gitignore").exists(),
            "no `.gitignore` may be written from the stale work-tree policy"
        );
    }

    /// T-000207 follow-up: the global-rules button renders `~/.claude/skills/`.
    /// It must collect pending hand-backs first, like every other render.
    #[test]
    fn test_global_rules_button_collects_pending_handbacks() {
        let db_dir = TempDir::new().unwrap();
        let db = AppDb::new(db_dir.path().join("test.db")).unwrap();
        crate::template_seeder::seed_bundled_templates(&db).unwrap();
        let home = TempDir::new().unwrap();
        let repo_dir = TempDir::new().unwrap();
        db.insert_local_repository(&repo_dir.path().to_string_lossy(), "agentrepo", None, None)
            .unwrap();
        crate::sync::render_skills_to_repo(&db, repo_dir.path()).unwrap();
        let skills = repo_dir.path().join("docs").join("sdh_skills");
        let edited = hand_back_edit(repo_dir.path(), "sdh-retro");

        let result = sync_global_claude_md_in(&db, home.path()).unwrap();
        assert_eq!(result.rules.taken, vec!["sdh-retro".to_string()]);

        assert_eq!(
            db.get_template_file("_global", "skill.sdh-retro.md.tmpl")
                .unwrap()
                .unwrap()
                .content,
            edited,
            "the pending hand-back became the rule"
        );
        assert!(!skills.join("sdh-retro.md.approved").exists());
        assert_eq!(
            fs::read_to_string(
                home.path()
                    .join(".claude")
                    .join("skills")
                    .join("sdh-retro")
                    .join("SKILL.md")
            )
            .unwrap(),
            edited,
            "the user-level skill carries the taken-up text"
        );
    }

    // T-000173: a consumer connected to a codex sees one incoming edge per
    // shared lane, with the codex source folder's file count.
    #[test]
    fn test_codex_edges_incoming_edge_for_admin_lane() {
        let db = make_db();
        let tmp = TempDir::new().unwrap();

        let codex = db.create_project("MyCodex", None, "codex").unwrap();
        let consumer = db.create_project("Consumer", None, "standard").unwrap();

        // Codex admin_client repo with a practices/ folder holding 2 files.
        let cx_admin = tmp.path().join("codex-admin");
        let practices = cx_admin.join("practices");
        fs::create_dir_all(&practices).unwrap();
        fs::write(practices.join("intro.md"), "intro").unwrap();
        fs::write(practices.join("style.md"), "style").unwrap();
        db.insert_local_repository(
            cx_admin.to_str().unwrap(),
            "codex-admin",
            Some(codex.id),
            Some("admin_client"),
        )
        .unwrap();

        // Consumer admin_client repo (same lane).
        let co_admin = tmp.path().join("consumer-admin");
        fs::create_dir_all(&co_admin).unwrap();
        db.insert_local_repository(
            co_admin.to_str().unwrap(),
            "consumer-admin",
            Some(consumer.id),
            Some("admin_client"),
        )
        .unwrap();

        db.connect_codex(consumer.id, codex.id).unwrap();

        let edges = codex_edges_for(&db, consumer.id).unwrap();

        assert_eq!(edges.len(), 1, "one lane shared → one edge: {:?}", edges);
        let e = &edges[0];
        assert_eq!(e.direction, "incoming");
        assert_eq!(e.lane, "admin_client");
        assert_eq!(e.codex_name, "MyCodex");
        assert_eq!(e.consumer_name, "Consumer");
        assert_eq!(e.source_repo, "codex-admin");
        assert_eq!(e.target_repo, "consumer-admin");
        assert_eq!(e.inbox, "docs/codex/MyCodex/");
        assert_eq!(e.file_count, 2);
        // Inbox not created yet → the edge reports pending.
        assert_eq!(e.status, "pending", "undelivered svod is pending");
    }

    // T-000173: once the consumer inbox mirrors the codex source, the edge
    // reports synced; a stale/edited source flips it back to pending.
    #[test]
    fn test_codex_edge_status_synced_then_pending() {
        let db = make_db();
        let tmp = TempDir::new().unwrap();

        let codex = db.create_project("MyCodex", None, "codex").unwrap();
        let consumer = db.create_project("Consumer", None, "standard").unwrap();

        let cx_admin = tmp.path().join("codex-admin");
        let practices = cx_admin.join("practices");
        fs::create_dir_all(&practices).unwrap();
        fs::write(practices.join("intro.md"), "intro").unwrap();
        db.insert_local_repository(
            cx_admin.to_str().unwrap(),
            "codex-admin",
            Some(codex.id),
            Some("admin_client"),
        )
        .unwrap();

        let co_admin = tmp.path().join("consumer-admin");
        // Inbox mirrors the source exactly → synced.
        let inbox = co_admin.join("docs").join("codex").join("MyCodex");
        fs::create_dir_all(&inbox).unwrap();
        fs::write(inbox.join("intro.md"), "intro").unwrap();
        db.insert_local_repository(
            co_admin.to_str().unwrap(),
            "consumer-admin",
            Some(consumer.id),
            Some("admin_client"),
        )
        .unwrap();
        db.connect_codex(consumer.id, codex.id).unwrap();

        assert_eq!(
            codex_edges_for(&db, consumer.id).unwrap()[0].status,
            "synced"
        );

        // Edit the source → inbox now stale → pending.
        fs::write(practices.join("intro.md"), "intro v2").unwrap();
        assert_eq!(
            codex_edges_for(&db, consumer.id).unwrap()[0].status,
            "pending"
        );
    }
}

// ── T-000137: per-repo auto-commit branch selector ────────────────────────────

#[tauri::command(async)]
pub fn get_autocommit_branch(db: State<AppDb>, repo_id: i64) -> Result<Option<String>, String> {
    db.get_autocommit_branch(repo_id).map_err(|e| e.to_string())
}

/// T-000198: the branch the repo's checkout is on right now, so RepoDetail can
/// say the auto-commit is paused when it differs from the configured one.
/// Computed live, never stored. `None` when the repo has no local checkout, is
/// not a git repo, git is unavailable, or HEAD is detached / unborn.
/// Async: it spawns git, which must not run on the UI thread.
#[tauri::command(async)]
pub fn get_repo_current_branch(db: State<AppDb>, repo_id: i64) -> Result<Option<String>, String> {
    repo_current_branch(&db, repo_id)
}

fn repo_current_branch(db: &AppDb, repo_id: i64) -> Result<Option<String>, String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let Some(path) = repo.local_path.as_deref() else {
        return Ok(None);
    };
    let path = Path::new(path);
    if !crate::git_ops::is_git_repo(path) {
        return Ok(None);
    }
    let Some(git) = crate::git_ops::cached_git() else {
        return Ok(None);
    };
    crate::git_ops::current_branch(&git, path)
}

#[cfg(test)]
mod current_branch_tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?}: {:?}", args, out);
    }

    #[test]
    fn test_repo_current_branch_reads_the_checkout() {
        let db = AppDb::new(std::path::PathBuf::from(":memory:")).unwrap();
        let dir = TempDir::new().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let repo = db
            .insert_local_repository(&dir.path().to_string_lossy(), "wb", None, None)
            .unwrap();
        assert_eq!(
            repo_current_branch(&db, repo.id).unwrap(),
            Some("dev".to_string())
        );
    }

    #[test]
    fn test_repo_current_branch_is_none_outside_git() {
        let db = AppDb::new(std::path::PathBuf::from(":memory:")).unwrap();
        let dir = TempDir::new().unwrap();
        let repo = db
            .insert_local_repository(&dir.path().to_string_lossy(), "plain", None, None)
            .unwrap();
        assert_eq!(repo_current_branch(&db, repo.id).unwrap(), None);
    }
}

#[tauri::command(async)]
pub fn set_autocommit_branch(
    db: State<AppDb>,
    repo_id: i64,
    branch: Option<String>,
) -> Result<(), String> {
    // T-000243 review (eighteenth pass): the branch is the shared pass's own
    // branch — the guarded setter bumps the lifecycle generation so an
    // in-flight pass cannot keep pushing to the old recipient set.
    crate::sync::shared::set_autocommit_branch_guarded(&db, repo_id, branch.as_deref())
}

// ── v0.20.0: Task sync commands ───────────────────────────────────────────────

#[tauri::command(async)]
pub fn sync_tasks_for_repo_cmd(
    db: State<AppDb>,
    repo_id: i64,
) -> Result<crate::sync::SyncTasksReport, String> {
    let guard = sync::shared::specs_policy_guard(repo_id);
    let _lock = guard.lock().unwrap();
    let result = crate::sync::sync_tasks_for_repo(&db, repo_id)?;
    if result.events_emitted > 0 || result.imported > 0 {
        let _ = db.insert_sync_event(
            Some(repo_id),
            "tasks",
            &chrono::Utc::now().to_rfc3339(),
            (result.events_emitted + result.imported) as i64,
            None,
        );
    }
    Ok(result)
}

#[tauri::command(async)]
pub fn read_tasks_from_db(
    db: State<AppDb>,
    repo_id: i64,
) -> Result<Vec<crate::models::Task>, String> {
    db.list_tasks_by_repo(repo_id, "todo")
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn read_done_from_db(
    db: State<AppDb>,
    repo_id: i64,
) -> Result<Vec<crate::models::Task>, String> {
    db.list_tasks_by_repo(repo_id, "done")
        .map_err(|e| e.to_string())
}
