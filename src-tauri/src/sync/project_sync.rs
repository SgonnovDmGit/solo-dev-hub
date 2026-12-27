// T-000098b: `sync_project` orchestration extracted out of the command layer
// into the sync domain module. The Tauri command `commands::sync::sync_project`
// is now a thin wrapper delegating to `run_project_sync`. Pure structural
// decomposition — zero behavior change vs the pre-split handler.
//
// Layout:
// - `SyncCounters`  — accumulator threaded `&mut` through every helper.
// - `SkeletonTemplates` + `load_skeleton_templates` — the four `_global`
//   doc templates, loaded once and reused across the Phase-0 loops.
// - `write_repo_skeletons` — the per-repo 6-file skeleton write (collapses the
//   two previously-duplicated Phase-0 loop bodies).
// - `sync_client_to_server` / `sync_server_to_microservice` /
//   `sync_microservice_to_parents` — the three directional copy blocks.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::db::AppDb;
use crate::models::{
    lookup, AdminCheck, BusyRepo, Repository, SyncIssue, SyncIssueCode as Code, SyncResult,
};
use crate::sync;
use crate::sync::project_rest;

/// Mutable accumulator for one `run_project_sync` pass. `copied` counts REQ /
/// api / handlers copies into a recipient, `responses` counts `.response.md`
/// copy-backs, `migrated` counts one-time folder/file migrations + rename
/// replays, `errors` collects non-fatal per-item failures surfaced to the user.
struct SyncCounters {
    exchange: sync::shared::exchange::Exchange,
    copied: usize,
    responses: usize,
    migrated: usize,
    errors: Vec<SyncIssue>,
    /// T-000205: skills whose text was taken back out of a flagged repo copy.
    rules_taken: Vec<String>,
    /// T-000207: `<skill> (<repo>)` markers found beside an already-canonical copy.
    rules_lost: Vec<String>,
    /// F-000039: base REQ filenames whose pair was auto-closed via `.impl.md`.
    auto_closed: Vec<String>,
    /// T-000137: display names of repos that received an SDH auto-commit of
    /// synced cross-repo files this pass.
    committed: Vec<String>,
    /// T-000227: administrator checks the frontend has to make (see
    /// `SyncResult::admin_checks`).
    admin_checks: Vec<AdminCheck>,
    /// T-000334: ids of the repos a step skipped because they were busy; only
    /// `finish_pass` decides which of them the user hears about.
    busy: BTreeSet<i64>,
}

impl SyncCounters {
    fn new() -> Self {
        Self {
            exchange: Default::default(),
            copied: 0,
            responses: 0,
            migrated: 0,
            errors: Vec::new(),
            rules_taken: Vec::new(),
            rules_lost: Vec::new(),
            auto_closed: Vec::new(),
            committed: Vec::new(),
            admin_checks: Vec::new(),
            busy: BTreeSet::new(),
        }
    }

    /// Record an issue once per pass. T-000198: two passes can meet the same
    /// fact — the rule refresh and the skeleton pass both render a held copy,
    /// a missing repo root is hit by the skeleton and the directional pass —
    /// and the owner should read it once.
    fn push(&mut self, issue: SyncIssue) {
        if !self.errors.contains(&issue) {
            self.errors.push(issue);
        }
    }

    fn extend(&mut self, issues: impl IntoIterator<Item = SyncIssue>) {
        for issue in issues {
            self.push(issue);
        }
    }

    fn into_result(self) -> SyncResult {
        SyncResult {
            copied: self.copied,
            responses: self.responses,
            migrated: self.migrated,
            errors: self.errors,
            rules_taken: self.rules_taken,
            rules_lost: self.rules_lost,
            auto_closed: self.auto_closed,
            committed: self.committed,
            admin_checks: self.admin_checks,
            busy: Vec::new(),
            complete: false,
        }
    }
}

// ── T-000198: issue builders shared by the directional passes ──────────────

/// `file` could not be copied into `target` (a repo, or a side of a pair).
fn copy_failed(file: &str, target: &str, e: impl std::fmt::Display) -> SyncIssue {
    SyncIssue::new(Code::CopyFailed, file)
        .target(target)
        .detail(e)
}

fn no_local_path(repo: &Repository) -> SyncIssue {
    SyncIssue::new(Code::NoLocalPath, repo.display_name())
}

/// T-000231: a repo that is another account's and sits in a shared project this
/// install only takes part in (contributor / pending). Such a repo stays in the
/// project so the project context is complete, but this install never cloned
/// it, so its missing local path is expected and not worth reporting. Never
/// true for the install's own repos, for ordinary projects, or while the
/// install's GitHub login is unknown.
fn is_uncloned_foreign_shared_repo(db: &AppDb, repo: &Repository) -> bool {
    let (Some(login), Some(gh), Some(project_id)) = (
        db.github_login(),
        repo.github_name.as_deref(),
        repo.project_id,
    ) else {
        return false;
    };
    if sync::shared_structure::repo_owner_is(gh, &login) {
        return false;
    }
    let Ok(peers) = db.list_repos_by_project(Some(project_id)) else {
        return false;
    };
    peers.iter().any(|p| {
        db.get_shared_state(p.id).is_ok_and(|s| {
            !s.shared_mode && matches!(s.shared_role.as_deref(), Some("contributor" | "pending"))
        })
    })
}

/// Push `NoLocalPath` for `repo` unless it is expected (see
/// [`is_uncloned_foreign_shared_repo`]).
fn report_no_local_path(db: &AppDb, c: &mut SyncCounters, repo: &Repository) {
    if !is_uncloned_foreign_shared_repo(db, repo) {
        c.push(no_local_path(repo));
    }
}

/// `ensure_root_exists` failed. The detail is the path, not its English message.
fn root_missing(repo: &Repository) -> SyncIssue {
    let issue = SyncIssue::new(Code::RootMissing, repo.display_name());
    match repo.local_path.as_deref() {
        Some(p) => issue.detail(p),
        None => issue,
    }
}

/// Both the old and the new folder exist under `parent`.
fn rename_collision(old: &str, new: &str, parent: &Path) -> SyncIssue {
    let parent = parent
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| parent.display().to_string());
    SyncIssue::new(Code::RenameCollision, old)
        .target(new)
        .detail(format!("{}/", parent))
}

fn rename_failed(old: &str, new: &str, e: impl std::fmt::Display) -> SyncIssue {
    SyncIssue::new(Code::RenameReplayFailed, old)
        .target(new)
        .detail(e)
}

/// The rename log of `what` could not be read from the database.
fn renames_lookup(what: &str, e: impl std::fmt::Display) -> SyncIssue {
    SyncIssue::lookup(lookup::RENAMES, what).detail(e)
}

/// A Case B / Case C migration that failed; `detail` is the path + raw OS error.
fn migration_issue(subject: &str, detail: impl std::fmt::Display) -> SyncIssue {
    SyncIssue::new(Code::MigrationFailed, subject).detail(detail)
}

/// A connected microservice project resolves no server repo.
fn no_server_repo(db: &AppDb, ms_project_id: i64) -> SyncIssue {
    let name = db
        .get_project(ms_project_id)
        .map(|p| p.name)
        .unwrap_or_else(|_| format!("#{}", ms_project_id));
    SyncIssue::new(Code::MissingCounterpart, name).target("server")
}

/// The four `_global` doc templates written to every repo during Phase-0.
/// Empty string when a template is absent — downstream helpers no-op on empty.
struct SkeletonTemplates {
    gitignore: String,
    gitattributes: String,
    todo: String,
    bug_reports: String,
}

fn load_skeleton_templates(db: &AppDb) -> SkeletonTemplates {
    let load = |name: &str| -> String {
        db.get_template_file("_global", name)
            .ok()
            .flatten()
            .map(|t| t.content)
            .unwrap_or_default()
    };
    SkeletonTemplates {
        gitignore: load(".gitignore.tmpl"),
        gitattributes: load(".gitattributes.tmpl"),
        todo: load("todo.md.tmpl"),
        bug_reports: load("bug-reports.md.tmpl"),
    }
}

/// Write the Phase-0 skeleton files (project.md + CLAUDE.md section +
/// .gitignore + .gitattributes + todo.md + bug-reports.md) into a single repo.
/// Each failure is surfaced as a per-file issue keyed by the repo; callers own
/// the no-local_path / ensure_root_exists guards (their wording differs per
/// caller). `md_project_id` is the project whose project.md is generated —
/// the current project for repos, the microservice-project for ms-servers.
fn write_repo_skeletons(
    db: &AppDb,
    md_project_id: i64,
    base: &Path,
    repo: &Repository,
    tpl: &SkeletonTemplates,
    quiet_conflicts: &[String],
    shared: &sync::shared::SharedSync,
    git: Option<&crate::git_ops::GitBinary>,
    c: &mut SyncCounters,
) {
    let role = repo.role.as_deref();
    let label = repo.display_name();
    let label = label.as_str();
    let file_issue = |file: &str, e: String| {
        SyncIssue::new(Code::ManagedFileFailed, label)
            .target(file)
            .detail(e)
    };
    if let Err(e) = sync::generate_project_md(db, md_project_id, base) {
        c.push(file_issue("docs/project.md", e));
    }
    // F-000044: the shared-repo block (owner, branch, this install's band).
    let shared_structure = shared.structure_of(repo.id);
    // The SharedSync itself, kept reachable under its own name — `shared`
    // below is shadowed by the shared-or-not bool.
    let shared_sync = shared;
    let shared_block = sync::shared_block_for(db, repo, shared_structure);
    if let Err(e) = sync::update_claude_md_section(
        db,
        Some(md_project_id),
        role,
        &shared_block,
        &base.join("CLAUDE.md"),
    ) {
        c.push(file_issue("CLAUDE.md", e));
    }
    // F-000044: a shared repo (any role) renders the blocks without the shared
    // paths; the same text for the owner and for contributors, so it never churns.
    // T-000243: the render drops `docs/superpowers/` only while the effective
    // policy shares it; opted out, the managed render keeps ignoring the folder.
    // T-000243 review (second pass): the guard spans the policy read AND the
    // `.gitignore` WRITE below — binding it inside the `else` let it drop
    // before the write, so an old-ON render could land after an OFF save or
    // overwrite a newer OFF render.
    // The structure state comes from phase A's discovery as a TRI-STATE: a
    // REFUSED structure (malformed / untrusted authoritative copy) skips the
    // render with an issue instead of re-reading the work tree, whose stale
    // policy is exactly what the refusal rejected. T-000243 review (third
    // pass): a shared repo with NO pass in this SharedSync (phase A is
    // project-scoped — the server repo of a connected microservice belongs to
    // another project) is discovered HERE, under the render guard, the same
    // authoritative way phase A would have; the work-tree file alone may be a
    // stale copy whose policy the fetched origin ref has replaced or refused.
    // T-000243 review (fifteenth pass): the guard is taken for EVERY repo,
    // before the membership read — `is_shared_repo` is lifecycle state a
    // disable / enable / repath moves under the same guard, so reading it
    // first let a stale render keep `shared = true` after the repo left
    // shared mode and write the shared-mode blocks anyway. The fresh
    // membership decision and BOTH managed-block writes (.gitignore AND
    // .gitattributes) stay inside the one hold.
    let policy_guard = sync::shared::specs_policy_guard(repo.id);
    let Ok(_policy) = policy_guard.try_lock() else {
        c.busy.insert(repo.id);
        return;
    };
    // T-000243 review (sixteenth pass): the binding itself is lifecycle
    // state — re-read it under the guard. A repath that landed since the
    // caller captured `repo`/`base` makes every managed-block write below
    // target a detached checkout, so a stale binding skips them all.
    let binding_fresh = db
        .get_repository(repo.id)
        .map(|r| r.local_path == repo.local_path)
        .unwrap_or(false);
    let shared = binding_fresh && sync::shared::is_shared_repo(db, repo.id);
    let gitignore = if !binding_fresh {
        None
    } else if !shared {
        Some(sync::shared::gitignore_template_for(
            &tpl.gitignore,
            false,
            true,
        ))
    } else {
        match shared_sync.render_state_of(db, git, repo) {
            // Accepted by phase A (or the just-run discovery), or no structure
            // anywhere (the legacy default; `None` re-reads the work tree the
            // same validated way).
            Ok(state) => match sync::shared::effective_share_specs(db, repo, state.as_ref()) {
                Ok(share_specs) => Some(sync::shared::gitignore_template_for(
                    &tpl.gitignore,
                    true,
                    share_specs,
                )),
                Err(e) => {
                    c.push(file_issue(".gitignore", e));
                    None
                }
            },
            // Refused: no `.gitignore` is written for this repo this pass.
            Err(reason) => {
                c.push(file_issue(".gitignore", reason));
                None
            }
        }
    };
    if let Some(gitignore) = gitignore {
        if let Err(e) = sync::sync_gitignore_section(&gitignore, base) {
            c.push(file_issue(".gitignore", e));
        }
    }
    if shared {
        // Test rendezvous: fires while the guard is still held, right after
        // the write (see `render_write_probe`).
        #[cfg(test)]
        sync::shared::render_write_probe(repo.id, base);
    }
    if binding_fresh {
        // T-000243 review (seventeenth pass): the skill-copy render moved
        // inside this hold — `skips_rule_copies` is lifecycle state, and an
        // unguarded render could overwrite owner copies a concurrent shared
        // sync had just fast-forwarded in. `refresh_rules` stays outside:
        // it holds `rules_guard`, which must never nest inside this one.
        // A copy still flagged after the portfolio collection is held, not
        // written; after an uptake the refresh already rendered and
        // reported this repo, so `push` keeps each held copy to one line.
        // Р16: not in a repo where this install is a contributor or a
        // pending helper -- the owner's copies are the ones git carries.
        if !sync::skips_rule_copies(db, repo.id) {
            match sync::render_skills_to_repo(db, base) {
                Ok(r) => c.extend(r.held_issues(&sync::rule_copy_label(repo), quiet_conflicts)),
                Err(e) => c.push(file_issue("docs/sdh_skills/", e)),
            }
        }
        let gitattributes = sync::shared::gitattributes_template_for(&tpl.gitattributes, shared);
        if let Err(e) = sync::sync_gitattributes_section(&gitattributes, base) {
            c.push(file_issue(".gitattributes", e));
        }
    }
    drop(_policy);
    drop(policy_guard);
    if let Err(e) = sync::copy_doc_skeleton_if_missing(&tpl.todo, base, "todo.md") {
        c.push(file_issue("docs/todo.md", e));
    }
    if let Err(e) = sync::copy_doc_skeleton_if_missing(&tpl.bug_reports, base, "bug-reports.md") {
        c.push(file_issue("docs/bug-reports.md", e));
    }
}

/// T-000190: replay `renamed`'s repo renames on this side's InOutBox parents —
/// `outbox/<peer>/`, `inbox/<peer>/` and `pact/<peer>/` are all keyed by the
/// counterparty's canonical name, exactly like the legacy folders were.
/// Registry files are agent-owned and never moved here.
fn replay_inoutbox_renames(db: &AppDb, base: &Path, renamed: &Repository, c: &mut SyncCounters) {
    let Ok(renames) = db.list_renames_for_repo(renamed.id) else {
        return; // a failed lookup keeps the dirs as they are — never a guess
    };
    let root = base.join("docs").join("InOutBox");
    for lane in ["outbox", "inbox", "pact"] {
        let parent = root.join(lane);
        for r in &renames {
            match sync::replay_rename_in_dir(&parent, &r.old_canonical, &r.new_canonical) {
                Ok(sync::RenameOutcome::Renamed) => c.migrated += 1,
                Ok(sync::RenameOutcome::NoOp) => {}
                Ok(sync::RenameOutcome::Collision) => {
                    c.push(rename_collision(
                        &r.old_canonical,
                        &r.new_canonical,
                        &parent,
                    ));
                    // The new-named lane dir is live and never empties, so
                    // the collision would never resolve itself — merge the
                    // old dir's files into the live dir for the same peer.
                    let mut w = Vec::new();
                    match sync::merge_channel_dir(
                        &parent.join(&r.old_canonical),
                        &parent.join(&r.new_canonical),
                        &mut w,
                    ) {
                        Ok(n) => c.migrated += n,
                        Err(e) => {
                            c.push(migration_issue(&r.old_canonical, e));
                        }
                    }
                    c.extend(w);
                }
                Err(e) => c.push(rename_failed(&r.old_canonical, &r.new_canonical, e)),
            }
        }
    }
}

/// Fold a unified channel pass into the project counters — the same mapping
/// `run_peer_channels` already uses (prunes and teardowns are structural).
fn fold_channel(o: sync::PeerChannelOutcome, c: &mut SyncCounters) {
    c.copied += o.copied;
    c.migrated += o.pruned;
    c.auto_closed.extend(o.closed);
    c.extend(o.errors);
}

/// The pre-T-000190 REQ copy on the legacy role-named dirs — the fallback a
/// rolled-back pair migration leaves running for one more pass. Close
/// authorization already ran before either layout could mirror.
fn sync_req_pair_legacy(
    sender_dir: &Path,
    recipient_dir: &Path,
    sender_label: &str,
    recipient_label: &str,
    held: &std::collections::BTreeSet<String>,
    c: &mut SyncCounters,
) {
    for req_file in sync::scan_requirements(sender_dir) {
        if held.contains(&req_file) {
            continue;
        }
        let src = sender_dir.join(&req_file);
        let dst = recipient_dir.join(&req_file);
        match sync::copy_file_if_changed(&src, &dst) {
            Ok(true) => c.copied += 1,
            Ok(false) => {}
            Err(e) => c.push(copy_failed(&req_file, recipient_label, e)),
        }
    }
    for resp_file in sync::scan_responses(recipient_dir) {
        if held.contains(&resp_file) {
            continue;
        }
        let src = recipient_dir.join(&resp_file);
        let dst = sender_dir.join(&resp_file);
        match sync::copy_file_if_changed(&src, &dst) {
            Ok(true) => c.responses += 1,
            Ok(false) => {}
            Err(e) => c.push(copy_failed(&resp_file, sender_label, e)),
        }
    }
}

fn exchange_pair(
    db: &AppDb,
    sender: &Repository,
    recipient: &Repository,
    sides: &[(&Path, &Path)],
    c: &mut SyncCounters,
) {
    let mut out = sync::PeerChannelOutcome::default();
    if c.exchange.apply(db, sender, recipient, sides, &mut out) {
        fold_channel(out, c);
        return;
    }
    let held = sync::local_req_closure::before_mirror(Some(db), sender, recipient, sides, &mut out);
    fold_channel(out, c);
    if !sync::topology::remote_req::assigned(db, sender, recipient) {
        let mut warnings = Vec::new();
        let result = sync::migrate_local_req_pair(sides, &mut warnings, &held, true);
        c.extend(warnings);
        match result {
            Ok(o) => {
                c.migrated += o.migrated;
                if !o.channel_ready {
                    sync_req_pair_legacy(
                        sides[0].0,
                        sides[1].0,
                        &sender.display_name(),
                        &recipient.display_name(),
                        &held,
                        c,
                    );
                    return;
                }
            }
            Err(e) => {
                c.push(migration_issue(&sender.display_name(), e));
                return;
            }
        }
    }
    fold_channel(
        sync::sync_peer_pair_after_req_check(Some(db), sender, recipient, &held),
        c,
    );
}

/// Forward-slash repo-relative path for git calls (`git log -- <path>`).
fn fwd_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Names of legacy announcement files whose new-layout body was already
/// delivered and then cleaned: re-creating the body from the leftover
/// projection would resurrect an acknowledged announcement, so these names
/// are barred from re-migration — the projection retire pass owns them.
fn closed_announce_names(
    git: &crate::git_ops::GitBinary,
    root: &Path,
    legacy_dir: &Path,
    new_inbox: &Path,
) -> std::collections::BTreeSet<String> {
    let mut closed = std::collections::BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(legacy_dir) else {
        return closed;
    };
    for e in entries.filter_map(|e| e.ok()) {
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !(name.starts_with("ANNOUNCE-") && name.ends_with(".md")) {
            continue;
        }
        if new_inbox.join(&name).exists() {
            continue; // a live body means the pair is still open
        }
        let rel = fwd_rel(root, &new_inbox.join(&name));
        if matches!(crate::git_ops::path_in_history(git, root, &rel), Ok(true)) {
            closed.insert(name);
        }
    }
    closed
}

/// The transition dual-write (T-000245, `ANNOUNCE_LEGACY_DUAL_WRITE`): every
/// ANNOUNCE body in a shared recipient's `inbox/<sender>/` also gets a
/// byte-identical file at the legacy role-named path — written ONCE per
/// publication. If the file is absent but git ever carried it, an old-style
/// delete-ack already happened and it must not be revived; an existing file
/// is the old agent's to delete and is never rewritten. Symmetrically, a
/// legacy file whose new-layout body was delivered and then cleaned retires
/// with it, while a file whose new body never existed is pre-migration
/// residue and stays.
fn deliver_announce_projections(
    git: &crate::git_ops::GitBinary,
    recipient_base: &Path,
    legacy_dir: &Path,
    new_inbox: &Path,
    c: &mut SyncCounters,
) {
    if !sync::ANNOUNCE_LEGACY_DUAL_WRITE {
        return;
    }
    for body in sync::announce_bodies(new_inbox) {
        let legacy = legacy_dir.join(&body);
        if legacy.exists() {
            continue;
        }
        let rel = fwd_rel(recipient_base, &legacy);
        match crate::git_ops::path_in_history(git, recipient_base, &rel) {
            Ok(true) => {} // delivered and delete-acked before — never revive
            Ok(false) => match std::fs::read(new_inbox.join(&body)) {
                Ok(bytes) => {
                    if let Some(p) = legacy.parent() {
                        if let Err(e) = std::fs::create_dir_all(p) {
                            c.push(migration_issue(&p.display().to_string(), e));
                            continue;
                        }
                    }
                    match std::fs::write(&legacy, &bytes) {
                        Ok(()) => c.copied += 1,
                        Err(e) => c.push(migration_issue(&legacy.display().to_string(), e)),
                    }
                }
                Err(e) => c.push(migration_issue(&body, e)),
            },
            Err(e) => c.push(migration_issue(&rel, e)),
        }
    }
    let Ok(entries) = std::fs::read_dir(legacy_dir) else {
        return;
    };
    for e in entries.filter_map(|e| e.ok()) {
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !(name.starts_with("ANNOUNCE-") && name.ends_with(".md")) {
            continue;
        }
        if new_inbox.join(&name).exists() {
            continue; // live pair — the projection stays for old agents
        }
        let rel = fwd_rel(recipient_base, &new_inbox.join(&name));
        match crate::git_ops::path_in_history(git, recipient_base, &rel) {
            // The new body existed and is gone — the pair closed; retire the
            // projection so no stale copy lingers for a fresh checkout.
            Ok(true) => match std::fs::remove_file(legacy_dir.join(&name)) {
                Ok(()) => c.migrated += 1,
                Err(e) => c.push(migration_issue(&name, e)),
            },
            Ok(false) => {} // never delivered on the new layout — residue stays
            Err(e) => c.push(migration_issue(&name, e)),
        }
    }
}

/// T-000245: migrate the recipient-side legacy announcement folder of one
/// vertical pair (server→client `server-announcements/<server>/`, ms→parent
/// `microservice-announcements/<ms-project>/`) onto the pairwise layout —
/// each body lands in the recipient's `inbox/<sender>/` replica AND the
/// sender's `outbox/<recipient>/` master — then honour the transition
/// dual-write for a shared recipient.
fn sync_announce_channel(
    db: &AppDb,
    git: Option<&crate::git_ops::GitBinary>,
    sender_base: &Path,
    sender: &Repository,
    recipient_base: &Path,
    recipient: &Repository,
    legacy_dir: &Path,
    c: &mut SyncCounters,
) {
    let sender_name = sender.canonical_folder_name();
    let recipient_name = recipient.canonical_folder_name();
    let new_inbox = sync::inbox_dir(recipient_base, &sender_name);
    let new_outbox = sync::outbox_dir(sender_base, &recipient_name);
    if sync::local_req_closure::is_shared(Some(db), sender)
        || sync::local_req_closure::is_shared(Some(db), recipient)
        || c.exchange.manages(sender.id)
        || c.exchange.manages(recipient.id)
    {
        if let Some(git) = git {
            let mut out = sync::PeerChannelOutcome::default();
            c.exchange
                .project_announcements(db, git, sender, recipient, legacy_dir, &mut out);
            fold_channel(out, c);
        }
        return;
    }
    let shared_recipient = db
        .get_shared_state(recipient.id)
        .map(|s| s.shared_mode)
        .unwrap_or(false);
    if shared_recipient && git.is_none() {
        // The delivery/ack fact store for a shared repo IS its git history;
        // without it an unclear state must not bootstrap blindly.
        c.push(
            SyncIssue::new(
                Code::MigrationFailed,
                format!("announcements → {}", recipient.display_name()),
            )
            .detail("shared announce migration needs git history"),
        );
        return;
    }
    let closed = match (shared_recipient, git) {
        (true, Some(g)) => closed_announce_names(g, recipient_base, legacy_dir, &new_inbox),
        _ => Default::default(),
    };
    let mut warnings = Vec::new();
    match sync::migrate_announce_dir(
        legacy_dir,
        &new_inbox,
        &new_outbox,
        shared_recipient,
        &closed,
        &mut warnings,
    ) {
        Ok(n) => c.migrated += n,
        Err(e) => c.push(migration_issue(&legacy_dir.display().to_string(), e)),
    }
    c.extend(warnings);
    if let (true, Some(g)) = (shared_recipient, git) {
        deliver_announce_projections(g, recipient_base, legacy_dir, &new_inbox, c);
    }
}

/// Client → Server REQ sync + Server → Client response copy-back + api.md /
/// handlers.md propagation. `srv_base` is the server repo root.
fn sync_client_to_server(
    db: &AppDb,
    srv: &Repository,
    srv_base: &Path,
    clients: &[&Repository],
    git: Option<&crate::git_ops::GitBinary>,
    c: &mut SyncCounters,
) {
    for client in clients {
        if let Some(issue) = sync::peer_channels::center_lane_conflict(db, client, srv) {
            c.push(issue);
            continue;
        }
        if let Some(ref client_path) = client.local_path {
            let client_base = Path::new(client_path);
            // B-001: skip clients whose folder was moved/deleted.
            if sync::ensure_root_exists(client_base).is_err() {
                c.push(root_missing(client));
                continue;
            }
            let client_label = client.display_name();
            let client_req_dir = client_base.join("docs").join("backend-requirements");
            // F-033: canonical_folder_name() is the single source of truth.
            let client_name = client.canonical_folder_name();
            let client_requirements_parent = srv_base.join("docs").join("client-requirements");
            // F-033 Stage 1e: replay client renames on server side before sync.
            // T-000190: a COLLISION leaves the old-named dir in place — its
            // files still belong to this pair, so it joins the migration as
            // an extra side instead of waiting for the blocking dir to retire.
            let mut req_collided: Vec<PathBuf> = Vec::new();
            match db.list_renames_for_repo(client.id) {
                Ok(renames) => {
                    for r in renames {
                        match sync::replay_rename_in_dir(
                            &client_requirements_parent,
                            &r.old_canonical,
                            &r.new_canonical,
                        ) {
                            Ok(sync::RenameOutcome::Renamed) => c.migrated += 1,
                            Ok(sync::RenameOutcome::NoOp) => {}
                            Ok(sync::RenameOutcome::Collision) => {
                                req_collided
                                    .push(client_requirements_parent.join(&r.old_canonical));
                                c.push(rename_collision(
                                    &r.old_canonical,
                                    &r.new_canonical,
                                    &client_requirements_parent,
                                ));
                            }
                            Err(e) => c.push(rename_failed(&r.old_canonical, &r.new_canonical, e)),
                        }
                    }
                }
                Err(e) => c.push(renames_lookup(&client_label, e)),
            }
            let srv_client_dir = client_requirements_parent.join(&client_name);

            // T-000190: replay renames on the InOutBox lanes too — the peer-named
            // dirs under outbox/, inbox/ and pact/ follow the counterparty's
            // canonical name exactly like the legacy folder did.
            if !c.exchange.manages(client.id) && !c.exchange.manages(srv.id) {
                replay_inoutbox_renames(db, client_base, srv, c);
                replay_inoutbox_renames(db, srv_base, client, c);
            }

            // T-000190: move the pair's legacy dirs onto the InOutBox layout —
            // sender backend-requirements -> outbox/<server>, recipient
            // client-requirements/<client> -> inbox/<client> — then run the
            // unified kind-aware pass for this pair in both directions. A
            // rolled-back migration leaves the legacy pair working one more
            // pass (channel never runs half old, half new).
            let srv_canonical = srv.canonical_folder_name();
            let client_out = sync::outbox_dir(client_base, &srv_canonical);
            let srv_in = sync::inbox_dir(srv_base, &client_name);
            let mut sides: Vec<(&Path, &Path)> = vec![
                (client_req_dir.as_path(), client_out.as_path()),
                (srv_client_dir.as_path(), srv_in.as_path()),
            ];
            for dir in &req_collided {
                sides.push((dir.as_path(), srv_in.as_path()));
            }
            exchange_pair(db, client, srv, &sides, c);

            // T-000245: the server→client announcement lane migrates onto the
            // same pair — the folder name follows the SENDER's canonical, so
            // server renames replay on it first.
            let ann_parent = client_base.join("docs").join("server-announcements");
            // T-000190: a rename COLLISION leaves the old-named folder beside
            // the new one — its files belong to this same lane and migrate in
            // this pass rather than on some later sync.
            let mut ann_collided: Vec<PathBuf> = Vec::new();
            if let Ok(renames) = db.list_renames_for_repo(srv.id) {
                for r in renames {
                    match sync::replay_rename_in_dir(
                        &ann_parent,
                        &r.old_canonical,
                        &r.new_canonical,
                    ) {
                        Ok(sync::RenameOutcome::Renamed) => c.migrated += 1,
                        Ok(sync::RenameOutcome::NoOp) => {}
                        Ok(sync::RenameOutcome::Collision) => {
                            ann_collided.push(ann_parent.join(&r.old_canonical));
                            c.push(rename_collision(
                                &r.old_canonical,
                                &r.new_canonical,
                                &ann_parent,
                            ));
                        }
                        Err(e) => c.push(rename_failed(&r.old_canonical, &r.new_canonical, e)),
                    }
                }
            }
            let ann_legacy = ann_parent.join(&srv_canonical);
            sync_announce_channel(db, git, srv_base, srv, client_base, client, &ann_legacy, c);
            for dir in &ann_collided {
                sync_announce_channel(db, git, srv_base, srv, client_base, client, dir, c);
            }

            // 0.9.0: api.md + handlers.md target moved to docs/server-api/
            // Auto-migrate old docs/api.md to docs/server-api/api.md.
            let old_api = client_base.join("docs").join("api.md");
            let new_api = client_base.join("docs").join("server-api").join("api.md");
            if old_api.exists() && !new_api.exists() {
                match sync::migrate_file(&old_api, &new_api) {
                    Ok(()) => c.migrated += 1,
                    Err(e) => c.push(migration_issue(
                        &format!("{}: docs/api.md", client_label),
                        e,
                    )),
                }
            }

            // Copy server's docs/api.md to client's docs/server-api/api.md
            let srv_api = srv_base.join("docs").join("api.md");
            if srv_api.exists() {
                match sync::copy_file_if_changed(&srv_api, &new_api) {
                    Ok(true) => c.copied += 1,
                    Ok(false) => {}
                    Err(e) => c.push(copy_failed("api.md", &client_label, e)),
                }
            }
            // M5 review-fix: `api.md` absent → silent skip, symmetric
            // with `handlers.md`. Freshly scaffolded servers that haven't
            // yet written their contract were generating an error toast
            // on every sync. Once the server writes api.md the next sync
            // picks it up normally; the "missing api.md" condition is
            // reported in the client's pre-flight check (see global
            // CLAUDE.md `# API contract sync`), not via sync errors.

            // Copy server's docs/handlers.md to client's docs/server-api/handlers.md
            // (optional — silent skip if missing)
            let srv_handlers = srv_base.join("docs").join("handlers.md");
            let client_handlers = client_base
                .join("docs")
                .join("server-api")
                .join("handlers.md");
            if srv_handlers.exists() {
                match sync::copy_file_if_changed(&srv_handlers, &client_handlers) {
                    Ok(true) => c.copied += 1,
                    Ok(false) => {}
                    Err(e) => c.push(copy_failed("handlers.md", &client_label, e)),
                }
            }

            // T-000139: blind-copy sender's docs/my_api/*.md into the client's server-api inbox.
            match sync::copy_my_api_dir(
                &srv_base.join("docs"),
                &client_base.join("docs").join("server-api"),
            ) {
                Ok(n) => c.copied += n,
                Err(e) => c.push(copy_failed("docs/my_api/", &client_label, e)),
            }
        }
    }
}

/// F-012: Server → Microservice sync. For each connected child-project, resolve
/// its single server-repo and sync REQ-*.md into that repo's
/// docs/server-requirements/, plus rename replays, Case B/C migrations, and
/// api.md / handlers.md propagation onto the parent.
///
/// T-000172: reused for connected **codices** too — the consumer↔codex REQ pair
/// is the same shape as parent↔microservice (anchored on each side's server
/// repo). `skip_api_contract` is set for codices: a svod has no `docs/api.md` /
/// `docs/my_api/`, so the api-contract propagation is skipped while the REQ /
/// response / rename-replay machinery runs identically.
fn sync_server_to_microservice(
    db: &AppDb,
    srv: &Repository,
    srv_base: &Path,
    microservice_ids: &[i64],
    skip_api_contract: bool,
    git: Option<&crate::git_ops::GitBinary>,
    c: &mut SyncCounters,
) {
    for ms_project_id in microservice_ids {
        let ms_server_repo = match db.server_repo_of_microservice(*ms_project_id) {
            Ok(r) => r,
            Err(_) => {
                c.push(no_server_repo(db, *ms_project_id));
                continue;
            }
        };
        if let Some(issue) = sync::peer_channels::center_lane_conflict(db, srv, &ms_server_repo) {
            c.push(issue);
            continue;
        }
        let ms_path = match ms_server_repo.local_path.as_deref() {
            Some(p) => p,
            None => {
                report_no_local_path(db, c, &ms_server_repo);
                continue;
            }
        };
        let ms_base = Path::new(ms_path);
        // B-001: skip microservices whose folder was moved/deleted.
        if sync::ensure_root_exists(ms_base).is_err() {
            c.push(root_missing(&ms_server_repo));
            continue;
        }
        let ms_label = ms_server_repo.display_name();
        // Resolve microservice-project name for subfolder on server side.
        let ms_project = match db.get_project(*ms_project_id) {
            Ok(p) => p,
            Err(e) => {
                c.push(SyncIssue::lookup(lookup::PROJECT, format!("#{}", ms_project_id)).detail(e));
                continue;
            }
        };
        let ms_name = ms_project.name; // retained for microservice-api/<ms_name>/ path
                                       // F-033: REQ sync folders use canonical repo name, not project name.
        let ms_canonical = ms_server_repo.canonical_folder_name();
        let parent_folder = srv.canonical_folder_name();
        let ms_req_parent = srv_base.join("docs").join("microservice-requirements");
        let ms_srv_parent = ms_base.join("docs").join("server-requirements");
        let remote_req = sync::topology::remote_req::assigned(db, srv, &ms_server_repo);

        // F-033 Stage 1f Case B: rename server-side folder <project-name>/ → <ms_canonical>/
        // for existing installations (one-time migration; idempotent on subsequent syncs).
        if !remote_req && ms_name != ms_canonical {
            let mut case_b_warnings = Vec::new();
            match sync::migrate_subfolder_rename(
                &ms_req_parent,
                &ms_name,
                &ms_canonical,
                &mut case_b_warnings,
            ) {
                Ok(true) => c.migrated += 1,
                Ok(false) => {}
                Err(e) => c.push(migration_issue(
                    &format!("{} → {}", ms_name, ms_canonical),
                    e,
                )),
            }
            c.extend(case_b_warnings);
        }

        // F-033 Stage 1e: replay ms-server-repo renames on parent side (microservice-requirements/).
        // T-000190: COLLISION survivors join the pair migration as extra
        // sides — the old dir's files still belong to this lane.
        let mut ms_req_collided: Vec<PathBuf> = Vec::new();
        match if remote_req {
            Ok(Vec::new())
        } else {
            db.list_renames_for_repo(ms_server_repo.id)
        } {
            Ok(renames) => {
                for r in renames {
                    match sync::replay_rename_in_dir(
                        &ms_req_parent,
                        &r.old_canonical,
                        &r.new_canonical,
                    ) {
                        Ok(sync::RenameOutcome::Renamed) => c.migrated += 1,
                        Ok(sync::RenameOutcome::NoOp) => {}
                        Ok(sync::RenameOutcome::Collision) => {
                            ms_req_collided.push(ms_req_parent.join(&r.old_canonical));
                            c.push(rename_collision(
                                &r.old_canonical,
                                &r.new_canonical,
                                &ms_req_parent,
                            ));
                        }
                        Err(e) => c.push(rename_failed(&r.old_canonical, &r.new_canonical, e)),
                    }
                }
            }
            Err(e) => c.push(renames_lookup(&ms_label, e)),
        }

        // T-000092: replay ms-PROJECT renames on parent side
        // (microservice-api/<ms-project-name>/). repo_renames doesn't
        // cover project renames because the folder is keyed by project
        // name, not repo canonical name.
        let ms_api_parent = srv_base.join("docs").join("microservice-api");
        match db.list_renames_for_project(*ms_project_id) {
            Ok(renames) => {
                for r in renames {
                    match sync::replay_rename_in_dir(&ms_api_parent, &r.old_name, &r.new_name) {
                        Ok(sync::RenameOutcome::Renamed) => c.migrated += 1,
                        Ok(sync::RenameOutcome::NoOp) => {}
                        Ok(sync::RenameOutcome::Collision) => {
                            c.push(rename_collision(&r.old_name, &r.new_name, &ms_api_parent))
                        }
                        Err(e) => c.push(rename_failed(&r.old_name, &r.new_name, e)),
                    }
                }
            }
            Err(e) => c.push(renames_lookup(&ms_name, e)),
        }

        // F-033 Stage 1e: replay server renames on ms side (server-requirements/).
        let mut srv_req_collided: Vec<PathBuf> = Vec::new();
        match if remote_req {
            Ok(Vec::new())
        } else {
            db.list_renames_for_repo(srv.id)
        } {
            Ok(renames) => {
                for r in renames {
                    match sync::replay_rename_in_dir(
                        &ms_srv_parent,
                        &r.old_canonical,
                        &r.new_canonical,
                    ) {
                        Ok(sync::RenameOutcome::Renamed) => c.migrated += 1,
                        Ok(sync::RenameOutcome::NoOp) => {}
                        Ok(sync::RenameOutcome::Collision) => {
                            srv_req_collided.push(ms_srv_parent.join(&r.old_canonical));
                            c.push(rename_collision(
                                &r.old_canonical,
                                &r.new_canonical,
                                &ms_srv_parent,
                            ));
                        }
                        Err(e) => c.push(rename_failed(&r.old_canonical, &r.new_canonical, e)),
                    }
                }
            }
            Err(e) => c.push(renames_lookup(&srv.display_name(), e)),
        }

        // F-033 Stage 1f Case C: migrate flat server-requirements/*.md to nested
        // server-requirements/<parent-canonical>/<filename>. Runs per (parent, ms) iteration
        // but idempotent — first parent's pass does the heavy lift, later parents see empty.
        let parents_for_ms = db
            .list_parents_of_microservice(*ms_project_id)
            .unwrap_or_default();
        let mut parent_candidates: Vec<(String, PathBuf)> = Vec::new();
        for parent_proj in &parents_for_ms {
            // server_repo_of_microservice works for any project_id — returns role=server repo.
            if let Ok(p_srv_repo) = db.server_repo_of_microservice(parent_proj.id) {
                if sync::topology::remote_req::assigned(db, &p_srv_repo, &ms_server_repo) {
                    continue;
                }
                if let Some(ref lp) = p_srv_repo.local_path {
                    let parent_req_dir = Path::new(lp)
                        .join("docs")
                        .join("microservice-requirements")
                        .join(&ms_canonical);
                    parent_candidates.push((p_srv_repo.canonical_folder_name(), parent_req_dir));
                }
            }
        }
        if !parent_candidates.is_empty() {
            let parent_copies = |name: &str| -> Vec<(String, PathBuf)> {
                parent_candidates
                    .iter()
                    .map(|(c, d)| (c.clone(), d.join(name)))
                    .collect()
            };
            let mut case_c_warnings = Vec::new();
            match sync::migrate_flat_to_nested(&ms_srv_parent, parent_copies, &mut case_c_warnings)
            {
                Ok(n) => c.migrated += n,
                Err(e) => c.push(migration_issue(&ms_label, e)),
            }
            c.extend(case_c_warnings);
        }

        let srv_ms_dir = ms_req_parent.join(&ms_canonical);
        // F-033: nested per parent-server so multi-parent microservices don't collide.
        let ms_srv_dir = ms_srv_parent.join(&parent_folder);

        // T-000190: renames replay on the InOutBox lanes too (peer-named dirs).
        if !c.exchange.manages(srv.id) && !c.exchange.manages(ms_server_repo.id) {
            replay_inoutbox_renames(db, srv_base, &ms_server_repo, c);
            replay_inoutbox_renames(db, ms_base, srv, c);
        }

        // T-000190: server microservice-requirements/<ms> -> outbox/<ms>,
        // microservice server-requirements/<parent> -> inbox/<parent>; then the
        // unified kind-aware pass for this pair in both directions.
        let srv_out = sync::outbox_dir(srv_base, &ms_canonical);
        let ms_in = sync::inbox_dir(ms_base, &parent_folder);
        let mut sides: Vec<(&Path, &Path)> = vec![
            (srv_ms_dir.as_path(), srv_out.as_path()),
            (ms_srv_dir.as_path(), ms_in.as_path()),
        ];
        for dir in &ms_req_collided {
            sides.push((dir.as_path(), srv_out.as_path()));
        }
        for dir in &srv_req_collided {
            sides.push((dir.as_path(), ms_in.as_path()));
        }
        exchange_pair(db, srv, &ms_server_repo, &sides, c);

        // T-000245: the ms→parent announcement lane migrates onto the same
        // pair — folder named by the ms PROJECT (like microservice-api), so
        // project renames replay on it before the files move.
        let ann_parent = srv_base.join("docs").join("microservice-announcements");
        let mut ann_collided: Vec<PathBuf> = Vec::new();
        match db.list_renames_for_project(*ms_project_id) {
            Ok(renames) => {
                for r in renames {
                    match sync::replay_rename_in_dir(&ann_parent, &r.old_name, &r.new_name) {
                        Ok(sync::RenameOutcome::Renamed) => c.migrated += 1,
                        Ok(sync::RenameOutcome::NoOp) => {}
                        Ok(sync::RenameOutcome::Collision) => {
                            ann_collided.push(ann_parent.join(&r.old_name));
                            c.push(rename_collision(&r.old_name, &r.new_name, &ann_parent))
                        }
                        Err(e) => c.push(rename_failed(&r.old_name, &r.new_name, e)),
                    }
                }
            }
            Err(e) => c.push(renames_lookup(&ms_name, e)),
        }
        let ann_legacy = ann_parent.join(&ms_name);
        sync_announce_channel(
            db,
            git,
            ms_base,
            &ms_server_repo,
            srv_base,
            srv,
            &ann_legacy,
            c,
        );
        // T-000190: a rename COLLISION leaves the old-named folder beside the
        // new one — its files belong to this same lane and migrate this pass.
        for dir in &ann_collided {
            sync_announce_channel(db, git, ms_base, &ms_server_repo, srv_base, srv, dir, c);
        }

        // 0.9.0: Microservice → Parent server — api.md + handlers.md + my_api.
        // Target on parent: docs/microservice-api/<ms-project-name>/{api,handlers}.md.
        // T-000172: skipped for codices — a svod has no api contract, only its
        // practices (delivered by the separate broadcast pass).
        if !skip_api_contract {
            let ms_api_src = ms_base.join("docs").join("api.md");
            let ms_api_dst = srv_base
                .join("docs")
                .join("microservice-api")
                .join(&ms_name)
                .join("api.md");
            if ms_api_src.exists() {
                match sync::copy_file_if_changed(&ms_api_src, &ms_api_dst) {
                    Ok(true) => c.copied += 1,
                    Ok(false) => {}
                    Err(e) => c.push(copy_failed(
                        &format!("{}: api.md", ms_label),
                        &srv.display_name(),
                        e,
                    )),
                }
            }
            let ms_handlers_src = ms_base.join("docs").join("handlers.md");
            let ms_handlers_dst = srv_base
                .join("docs")
                .join("microservice-api")
                .join(&ms_name)
                .join("handlers.md");
            if ms_handlers_src.exists() {
                match sync::copy_file_if_changed(&ms_handlers_src, &ms_handlers_dst) {
                    Ok(true) => c.copied += 1,
                    Ok(false) => {}
                    Err(e) => c.push(copy_failed(
                        &format!("{}: handlers.md", ms_label),
                        &srv.display_name(),
                        e,
                    )),
                }
            }

            // T-000139: blind-copy the microservice's docs/my_api/*.md into the parent's microservice-api/<ms_name> inbox.
            match sync::copy_my_api_dir(
                &ms_base.join("docs"),
                &srv_base
                    .join("docs")
                    .join("microservice-api")
                    .join(&ms_name),
            ) {
                Ok(n) => c.copied += n,
                Err(e) => c.push(copy_failed(
                    &format!("{}: docs/my_api/", ms_label),
                    &srv.display_name(),
                    e,
                )),
            }
        }
    }
}

/// B-000019/B-000020: MS-driven sync — when the current project is a
/// microservice, fan out to each connected parent server. Mirrors the
/// parent-driven block but with the MS as initiator. Without this, pressing
/// Sync on an MS project is a no-op (its clients/microservices loops are
/// empty), so api.md edits never propagate and parents stay out of sync until
/// they happen to trigger Sync themselves. Rename-replay is intentionally not
/// duplicated here — parent-driven sync remains the authority for that, this
/// block does the steady-state file copies only.
///
/// T-000172: also driven for a **codex** initiator (its consumers are the
/// "parents"). `skip_api` is set for codices — a svod pushes no api.md/my_api to
/// consumers (that's the broadcast pass), only its REQ responses.
fn sync_microservice_to_parents(
    db: &AppDb,
    project_id: i64,
    ms_server: &Repository,
    skip_api: bool,
    git: Option<&crate::git_ops::GitBinary>,
    c: &mut SyncCounters,
) {
    if let Some(ref ms_path) = ms_server.local_path {
        let ms_base = Path::new(ms_path);
        if sync::ensure_root_exists(ms_base).is_err() {
            c.push(root_missing(ms_server));
        } else {
            let ms_canonical = ms_server.canonical_folder_name();
            let ms_project_name = db
                .get_project(project_id)
                .map(|p| p.name)
                .unwrap_or_default();
            let parents = db
                .list_parents_of_microservice(project_id)
                .unwrap_or_default();
            for parent_project in &parents {
                let parent_repos = match db.list_repos_by_project(Some(parent_project.id)) {
                    Ok(r) => r,
                    Err(e) => {
                        c.push(
                            SyncIssue::lookup(lookup::REPOS, parent_project.name.clone()).detail(e),
                        );
                        continue;
                    }
                };
                let Some(parent_server) = parent_repos
                    .iter()
                    .find(|r| r.role.as_deref() == Some("server"))
                else {
                    c.push(
                        SyncIssue::new(Code::MissingCounterpart, parent_project.name.clone())
                            .target("server"),
                    );
                    continue;
                };
                let Some(ref parent_local) = parent_server.local_path else {
                    report_no_local_path(db, c, parent_server);
                    continue;
                };
                if let Some(issue) =
                    sync::peer_channels::center_lane_conflict(db, parent_server, ms_server)
                {
                    c.push(issue);
                    continue;
                }
                let parent_base = Path::new(parent_local);
                if sync::ensure_root_exists(parent_base).is_err() {
                    c.push(root_missing(parent_server));
                    continue;
                }
                let parent_label = parent_server.display_name();
                let parent_canonical = parent_server.canonical_folder_name();

                // MS → parent: api.md + handlers.md + my_api. T-000172: skipped
                // for a codex initiator — the svod carries no api contract.
                if !skip_api {
                    for filename in ["api.md", "handlers.md"] {
                        let src = ms_base.join("docs").join(filename);
                        if !src.exists() {
                            continue;
                        }
                        let dst = parent_base
                            .join("docs")
                            .join("microservice-api")
                            .join(&ms_project_name)
                            .join(filename);
                        match sync::copy_file_if_changed(&src, &dst) {
                            Ok(true) => c.copied += 1,
                            Ok(false) => {}
                            Err(e) => c.push(copy_failed(filename, &parent_label, e)),
                        }
                    }

                    // T-000139: blind-copy the ms's docs/my_api/*.md into the parent's microservice-api/<ms_project_name> inbox.
                    match sync::copy_my_api_dir(
                        &ms_base.join("docs"),
                        &parent_base
                            .join("docs")
                            .join("microservice-api")
                            .join(&ms_project_name),
                    ) {
                        Ok(n) => c.copied += n,
                        Err(e) => c.push(copy_failed("docs/my_api/", &parent_label, e)),
                    }
                }

                // parent → MS: REQ-*.md (source of truth on parent side)
                let parent_ms_dir = parent_base
                    .join("docs")
                    .join("microservice-requirements")
                    .join(&ms_canonical);
                let ms_parent_dir = ms_base
                    .join("docs")
                    .join("server-requirements")
                    .join(&parent_canonical);

                // T-000190: same pair migration + unified pass as the
                // parent-driven side — an MS-initiated sync is no longer a
                // lesser pass; idempotent when the parent already migrated.
                if !c.exchange.manages(parent_server.id) && !c.exchange.manages(ms_server.id) {
                    replay_inoutbox_renames(db, parent_base, ms_server, c);
                    replay_inoutbox_renames(db, ms_base, parent_server, c);
                }
                let parent_out = sync::outbox_dir(parent_base, &ms_canonical);
                let ms_in = sync::inbox_dir(ms_base, &parent_canonical);
                let sides = [
                    (parent_ms_dir.as_path(), parent_out.as_path()),
                    (ms_parent_dir.as_path(), ms_in.as_path()),
                ];
                exchange_pair(db, parent_server, ms_server, &sides, c);

                // T-000245: same announce migration as the parent-driven
                // pass — idempotent, whichever side of the pair ran first.
                let ann_legacy = parent_base
                    .join("docs")
                    .join("microservice-announcements")
                    .join(&ms_project_name);
                sync_announce_channel(
                    db,
                    git,
                    ms_base,
                    ms_server,
                    parent_base,
                    parent_server,
                    &ann_legacy,
                    c,
                );
            }
        }
    }
}

/// Codex broadcast pass. Two directions, both idempotent:
/// - Consumer-driven: this project pulls every connected codex's svod into its
///   own same-role repos.
/// - Codex-driven: if this project IS a codex, it pushes its svod into every
///   connected consumer.
///
/// Folds each per-(codex,consumer) outcome into the shared counters — mirror
/// writes into `copied`, prunes into `migrated` (a structural change to the
/// consumer's mirror), errors appended.
/// Fold one per-(codex,consumer) outcome into the shared counters — mirror
/// writes into `copied`, prunes into `migrated`, errors appended.
fn fold_codex(o: sync::CodexBroadcastOutcome, c: &mut SyncCounters) {
    c.copied += o.copied;
    c.migrated += o.pruned;
    c.extend(o.errors);
}

fn run_codex_broadcast(db: &AppDb, project_id: i64, project_type: &str, c: &mut SyncCounters) {
    // T-000247: repos already swept this pass — a repo reachable from both
    // directions (or through two consumers) is prepared once.
    let mut swept: std::collections::HashSet<i64> = std::collections::HashSet::new();
    // Consumer-driven: pull each connected codex into this project.
    for codex_id in db.list_connected_codices(project_id).unwrap_or_default() {
        fold_codex(
            sync::broadcast_codex_to_consumer(db, codex_id, project_id),
            c,
        );
    }
    // ...then sweep this project's consumer repos against its FULL set.
    sweep_codex_roots(db, project_id, &mut swept, c);
    // Codex-driven: push this codex's svod into each connected consumer.
    if project_type == "codex" {
        for consumer in db
            .list_parents_of_microservice(project_id)
            .unwrap_or_default()
        {
            fold_codex(
                sync::broadcast_codex_to_consumer(db, project_id, consumer.id),
                c,
            );
            // ...and sweep that consumer with ITS full set — deleting the
            // other codices' mirrors because only ours is in scope would be
            // exactly the bug the set exists to prevent.
            sweep_codex_roots(db, consumer.id, &mut swept, c);
        }
    }
}

/// T-000247 D4/D4a: after a consumer project's mirrors are refreshed, delete
/// stray top-level entries of each of its lane repos' `docs/codex/` — entries
/// that are not a connected codex's mirror must not ride the shared pathspec
/// to a contributor. Sweep requires: ≥1 connected codex known LOCALLY (an
/// unresolved/empty set is "unknown", never proof of an empty inbox), the
/// repo's `local_path` fresh from the database, and `codex_sweep_allowed`
/// (fail-closed: shared repos only their main, role-less checkouts with a
/// structure/pin never). The per-repo `specs_policy_guard` serializes the
/// check+delete against lifecycle writers, same as the render sites.
fn sweep_codex_roots(
    db: &AppDb,
    consumer_project_id: i64,
    swept: &mut std::collections::HashSet<i64>,
    c: &mut SyncCounters,
) {
    let expected = match sync::codex::connected_codex_names(db, consumer_project_id) {
        Ok(n) if !n.is_empty() => n,
        Ok(_) => return,
        Err(e) => {
            c.push(
                SyncIssue::new(
                    Code::ManagedFileFailed,
                    format!("project #{}", consumer_project_id),
                )
                .target("docs/codex/")
                .detail(format!("could not resolve connected codices: {}", e)),
            );
            return;
        }
    };
    for lane in ["server", "admin_client"] {
        let Ok(repo) = db.repo_of_project_with_role(consumer_project_id, lane) else {
            continue;
        };
        if !swept.insert(repo.id) {
            continue;
        }
        let Some(local) = repo.local_path.as_deref().filter(|p| !p.trim().is_empty()) else {
            continue;
        };
        let root = Path::new(local);
        if !sync::codex::codex_inbox_root(root).exists() {
            // Never create the root just to clean it.
            continue;
        }
        let guard = sync::shared::specs_policy_guard(repo.id);
        let Ok(_g) = guard.try_lock() else { continue };
        match sync::shared::codex_sweep_allowed(db, &repo, root) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                c.push(
                    SyncIssue::new(Code::ManagedFileFailed, repo.display_name())
                        .target("docs/codex/")
                        .detail(format!(
                            "could not verify the repo state — sweep refused: {}",
                            e
                        )),
                );
                continue;
            }
        }
        match sync::codex::prepare_codex_root(root, Some(&expected)) {
            prep if prep.safe => {
                c.migrated += prep.pruned;
            }
            prep => {
                c.push(
                    SyncIssue::new(Code::ManagedFileFailed, repo.display_name())
                        .target("docs/codex/")
                        .detail(
                            prep.reason
                                .unwrap_or_else(|| "root not prepared".to_string()),
                        ),
                );
            }
        }
    }
}

/// T-000175: role-agnostic single consumer→codex REQ edge. `sender` is always
/// the consumer (raises the REQ), `recipient` is always the codex (answers with
/// a `.response.md`). Caller guarantees both repos have a `local_path` and their
/// roots exist. Mirrors the steady-state part of `sync_server_to_microservice`
/// (rename replay → auto-close → REQ copy → response copy-back).
///
/// Case B (flat→canonical server-side folder) and Case C (flat→nested ms-side
/// folder) migrations, plus api/handlers/my_api propagation, are intentionally
/// omitted here: codex REQ folders are born nested/canonical (no legacy flat
/// layout to migrate), and a svod carries no api contract (its practices ship
/// via the separate broadcast pass).
fn sync_req_pair(db: &AppDb, sender: &Repository, recipient: &Repository, c: &mut SyncCounters) {
    if let Some(issue) = sync::peer_channels::center_lane_conflict(db, sender, recipient) {
        c.push(issue);
        return;
    }
    let sender_base = Path::new(sender.local_path.as_deref().unwrap());
    let recipient_base = Path::new(recipient.local_path.as_deref().unwrap());

    let sender_req_parent = sender_base.join("docs").join("microservice-requirements");
    let recipient_srv_parent = recipient_base.join("docs").join("server-requirements");

    let sender_dir = sender_req_parent.join(recipient.canonical_folder_name());
    let recipient_dir = recipient_srv_parent.join(sender.canonical_folder_name());

    // Replay recipient (codex) repo renames on the sender's microservice-requirements/ side.
    // T-000190: COLLISION survivors join the pair migration as extra sides.
    let mut sender_req_collided: Vec<PathBuf> = Vec::new();
    match db.list_renames_for_repo(recipient.id) {
        Ok(renames) => {
            for r in renames {
                match sync::replay_rename_in_dir(
                    &sender_req_parent,
                    &r.old_canonical,
                    &r.new_canonical,
                ) {
                    Ok(sync::RenameOutcome::Renamed) => c.migrated += 1,
                    Ok(sync::RenameOutcome::NoOp) => {}
                    Ok(sync::RenameOutcome::Collision) => {
                        sender_req_collided.push(sender_req_parent.join(&r.old_canonical));
                        c.push(rename_collision(
                            &r.old_canonical,
                            &r.new_canonical,
                            &sender_req_parent,
                        ));
                    }
                    Err(e) => c.push(rename_failed(&r.old_canonical, &r.new_canonical, e)),
                }
            }
        }
        Err(e) => c.push(renames_lookup(&recipient.display_name(), e)),
    }

    // Replay sender (consumer) repo renames on the recipient's server-requirements/ side.
    let mut recipient_srv_collided: Vec<PathBuf> = Vec::new();
    match db.list_renames_for_repo(sender.id) {
        Ok(renames) => {
            for r in renames {
                match sync::replay_rename_in_dir(
                    &recipient_srv_parent,
                    &r.old_canonical,
                    &r.new_canonical,
                ) {
                    Ok(sync::RenameOutcome::Renamed) => c.migrated += 1,
                    Ok(sync::RenameOutcome::NoOp) => {}
                    Ok(sync::RenameOutcome::Collision) => {
                        recipient_srv_collided.push(recipient_srv_parent.join(&r.old_canonical));
                        c.push(rename_collision(
                            &r.old_canonical,
                            &r.new_canonical,
                            &recipient_srv_parent,
                        ));
                    }
                    Err(e) => c.push(rename_failed(&r.old_canonical, &r.new_canonical, e)),
                }
            }
        }
        Err(e) => c.push(renames_lookup(&sender.display_name(), e)),
    }

    // T-000190: same pair migration + unified pass — consumer
    // microservice-requirements/<codex> -> outbox/<codex>, codex
    // server-requirements/<consumer> -> inbox/<consumer>.
    if !c.exchange.manages(sender.id) && !c.exchange.manages(recipient.id) {
        replay_inoutbox_renames(db, sender_base, recipient, c);
        replay_inoutbox_renames(db, recipient_base, sender, c);
    }
    let sender_out = sync::outbox_dir(sender_base, &recipient.canonical_folder_name());
    let recipient_in = sync::inbox_dir(recipient_base, &sender.canonical_folder_name());
    let mut sides: Vec<(&Path, &Path)> = vec![
        (sender_dir.as_path(), sender_out.as_path()),
        (recipient_dir.as_path(), recipient_in.as_path()),
    ];
    for dir in &sender_req_collided {
        sides.push((dir.as_path(), sender_out.as_path()));
    }
    for dir in &recipient_srv_collided {
        sides.push((dir.as_path(), recipient_in.as_path()));
    }
    exchange_pair(db, sender, recipient, &sides, c);
}

/// T-000175: codex REQ channels, per-lane. Unlike the broadcast (svod content),
/// REQ/response between a consumer and a codex now follows the *same lane edges*
/// as the broadcast — `server↔server` and `admin_client↔admin_client` — instead
/// of being anchored solely on each side's server repo. An admin-only codex (no
/// server repo) therefore gets a working REQ channel on its admin lane.
///
/// Both orientations keep the consumer as the sender and the codex as the
/// recipient of a `sync_req_pair` edge.
/// T-000192: InOutBox channels between equals. For every repo of this project,
/// sync the channel with each of its peers — same-project same-role pairs plus
/// explicitly linked cross-project ones. Folds file writes into `copied`,
/// prunes and marker teardowns into `migrated` (both are structural changes to
/// the counterpart's folder), and closed exchanges into `auto_closed` alongside
/// the REQ pairs the same field already carries.
fn run_peer_channels(db: &AppDb, project_id: i64, c: &mut SyncCounters) {
    let o = sync::peer_channels::run_peer_channels_with(db, project_id, &mut c.exchange);
    c.copied += o.copied;
    c.migrated += o.pruned;
    c.auto_closed.extend(o.closed);
    c.extend(o.errors);
}

fn run_codex_req_channels(db: &AppDb, project_id: i64, project_type: &str, c: &mut SyncCounters) {
    const LANES: [&str; 2] = ["server", "admin_client"];

    // A repo passes the guard when it has a local_path and its root exists.
    // Returns None (after pushing an error) otherwise.
    let guard = |repo: &Repository, c: &mut SyncCounters| -> bool {
        let Some(ref lp) = repo.local_path else {
            report_no_local_path(db, c, repo);
            return false;
        };
        let base = Path::new(lp);
        if sync::ensure_root_exists(base).is_err() {
            c.push(root_missing(repo));
            return false;
        }
        true
    };

    // Consumer-driven: this project consumes every connected codex — one edge
    // per lane where both sides have a matching-role repo.
    for codex_id in db.list_connected_codices(project_id).unwrap_or_default() {
        for lane in LANES {
            let Ok(consumer_repo) = db.repo_of_project_with_role(project_id, lane) else {
                continue;
            };
            let Ok(codex_repo) = db.repo_of_project_with_role(codex_id, lane) else {
                continue;
            };
            if !guard(&consumer_repo, c) || !guard(&codex_repo, c) {
                continue;
            }
            sync_req_pair(db, &consumer_repo, &codex_repo, c);
        }
    }

    // Codex-driven: if this project IS a codex, drive the same per-lane edges
    // toward each connected consumer.
    if project_type == "codex" {
        for consumer in db
            .list_parents_of_microservice(project_id)
            .unwrap_or_default()
        {
            for lane in LANES {
                let Ok(codex_repo) = db.repo_of_project_with_role(project_id, lane) else {
                    continue;
                };
                let Ok(consumer_repo) = db.repo_of_project_with_role(consumer.id, lane) else {
                    continue;
                };
                if !guard(&consumer_repo, c) || !guard(&codex_repo, c) {
                    continue;
                }
                sync_req_pair(db, &consumer_repo, &codex_repo, c);
            }
        }
    }
}

/// Other project checkouts that the local server/microservice REQ pass writes.
pub(super) fn local_req_git_neighbors(db: &AppDb, project_id: i64) -> BTreeSet<i64> {
    let Ok(server) = db.server_repo_of_microservice(project_id) else {
        return BTreeSet::new();
    };
    let has_checkout = |repo: &Repository| {
        repo.local_path
            .as_deref()
            .is_some_and(|path| Path::new(path).is_dir())
    };
    if !has_checkout(&server) {
        return BTreeSet::new();
    }
    let mut neighbors = BTreeSet::new();
    for id in db
        .list_project_microservices(project_id)
        .unwrap_or_default()
    {
        if let Ok(child) = db.server_repo_of_microservice(id) {
            if has_checkout(&child) && !sync::topology::remote_req::assigned(db, &server, &child) {
                neighbors.insert(child.id);
            }
        }
    }
    if db
        .get_project(project_id)
        .is_ok_and(|p| p.project_type == "microservice")
    {
        for project in db
            .list_parents_of_microservice(project_id)
            .unwrap_or_default()
        {
            if let Ok(parent) = db.server_repo_of_microservice(project.id) {
                if has_checkout(&parent)
                    && !sync::topology::remote_req::assigned(db, &parent, &server)
                {
                    neighbors.insert(parent.id);
                }
            }
        }
    }
    neighbors
}

/// Commit, push and settle the shared passes selected before mirroring.
fn finish_shared(
    db: &AppDb,
    git: Option<&crate::git_ops::GitBinary>,
    shared: sync::shared::SharedSync,
    c: &mut SyncCounters,
    auto_activate: bool,
) {
    for check in &shared.admin_checks {
        if !c.admin_checks.contains(check) {
            c.admin_checks.push(check.clone());
        }
    }
    let out = shared.finish_with_activation(db, git, auto_activate);
    c.extend(out.issues);
    c.busy.extend(out.busy);
    for name in out.committed {
        if !c.committed.contains(&name) {
            c.committed.push(name);
        }
    }
}

/// Entry point of the sidebar "Sync" button for contributor mode: probe the
/// role-less foreign repos of the portfolio for a shared structure and, for
/// every project a probed repo ends up in, run that project's sync -- so the
/// join really starts (the project is created from the structure, the repo is
/// assigned with its role, a pending helper's request is committed and pushed
/// into the owner's dev branch). A contributor who has no project yet has
/// nothing else to press. The probe bypasses the 10-minute throttle (the user
/// asked for it); repos owned by this install's login are never touched.
pub fn probe_shared_repos(db: &AppDb, repo_id: Option<i64>) -> Result<SyncResult, String> {
    probe_shared_repos_scope(db, dirs::home_dir(), repo_id)
}

#[cfg(test)]
pub(crate) fn probe_shared_repos_in(
    db: &AppDb,
    home: Option<PathBuf>,
) -> Result<SyncResult, String> {
    probe_shared_repos_scope(db, home, None)
}

pub(super) fn probe_shared_repos_scope(
    db: &AppDb,
    home: Option<PathBuf>,
    repo_id: Option<i64>,
) -> Result<SyncResult, String> {
    let git = crate::git_ops::check_git_available();
    let shared = match repo_id {
        None => sync::shared::probe_role_less(db, git.as_ref()),
        Some(_) => sync::shared::probe_shared_candidates(db, git.as_ref(), repo_id),
    };
    // Projects of the repos the probe took over (a repo that was found shared
    // is in a project by now; one refused as untrusted is not).
    let mut projects: Vec<i64> = Vec::new();
    for handled in shared.handled.iter().filter(|_| repo_id.is_none()) {
        if let Ok(repo) = db.get_repository(*handled) {
            if let Some(pid) = repo.project_id {
                if !projects.contains(&pid) {
                    projects.push(pid);
                }
            }
        }
    }
    projects.sort_unstable();
    let mut c = SyncCounters::new();
    finish_shared(db, git.as_ref(), shared, &mut c, true);
    let mut merged = c.into_result();
    for pid in projects {
        // One project failing must not drop the probe's outcome or the others.
        let r = match run_project_sync_in(db, pid, home.clone()) {
            Ok(r) => r,
            Err(e) => {
                let name = db.get_project(pid).map(|p| p.name).unwrap_or_default();
                merged
                    .errors
                    .push(SyncIssue::new(Code::LookupFailed, name).detail(e));
                continue;
            }
        };
        merged.copied += r.copied;
        merged.responses += r.responses;
        merged.migrated += r.migrated;
        for issue in r.errors {
            if !merged.errors.contains(&issue) {
                merged.errors.push(issue);
            }
        }
        for check in r.admin_checks {
            if !merged.admin_checks.contains(&check) {
                merged.admin_checks.push(check);
            }
        }
        for (dst, src) in [
            (&mut merged.auto_closed, r.auto_closed),
            (&mut merged.committed, r.committed),
            (&mut merged.rules_taken, r.rules_taken),
            (&mut merged.rules_lost, r.rules_lost),
        ] {
            for x in src {
                if !dst.contains(&x) {
                    dst.push(x);
                }
            }
        }
    }
    Ok(merged)
}

/// Orchestrator for a full project sync — the body of the former
/// `sync_project` Tauri command. Writes Phase-0 skeletons to every repo, then
/// runs the directional REQ / api / handlers copies based on project topology.
#[cfg(test)]
pub fn run_project_sync(db: &AppDb, project_id: i64) -> Result<SyncResult, String> {
    run_project_sync_in(db, project_id, dirs::home_dir())
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSyncStage {
    WaitingForRepo,
    SharedRefs,
    RelatedRepos,
    Docs,
    Exchange,
    Publish,
    OtherRepos,
}

pub enum ProjectSyncObservation {
    Stage(ProjectSyncStage),
    OwnerFetched(i64),
}

/// The last step of a run of automatic passes: commit what they synced.
pub fn commit_synced_files(db: &AppDb) -> SyncResult {
    let mut c = SyncCounters::new();
    if let Some(git) = crate::git_ops::check_git_available() {
        autocommit_portfolio_repos(db, &git, &Default::default(), true, &mut c);
    }
    c.into_result()
}

pub fn run_project_sync_observed(
    db: &AppDb,
    project_id: i64,
    focus_repo: Option<i64>,
    automatic: bool,
    observe: &dyn Fn(ProjectSyncObservation),
) -> Result<SyncResult, String> {
    let home = dirs::home_dir();
    if automatic && focus_repo.is_none() {
        return automatic_pass(db, project_id, home, observe);
    }
    project_pass(db, project_id, home, true, focus_repo, !automatic, observe)
}

/// T-000347: a project where nothing has moved since a complete pass rests.
pub(super) fn automatic_pass(
    db: &AppDb,
    project_id: i64,
    home: Option<PathBuf>,
    observe: &dyn Fn(ProjectSyncObservation),
) -> Result<SyncResult, String> {
    if project_rest::waits_for_history(db, project_id) {
        return Ok(SyncCounters::new().into_result());
    }
    let key = || project_rest::project_key(db, project_id, home.as_deref());
    let before = key();
    if project_rest::project_rests(db, project_id, before) {
        return Ok(SyncCounters::new().into_result());
    }
    let result = project_pass(db, project_id, home.clone(), true, None, false, observe);
    let after = key().filter(|_| result.as_ref().is_ok_and(|r| r.complete));
    project_rest::settle_project(db, project_id, before, after);
    result
}

/// The body of `run_project_sync`, with the home directory injected.
///
/// T-000205 made a sync able to write into `~/.claude/skills/`, which a test
/// must never do against the real one. The seam exists so the ordering that
/// matters — collect the handed-back rules *before* anything renders over them —
/// can be exercised end to end in a sandbox.
pub(crate) fn run_project_sync_in(
    db: &AppDb,
    project_id: i64,
    home: Option<PathBuf>,
) -> Result<SyncResult, String> {
    run_project_sync_with_activation(db, project_id, home, true)
}

pub(super) fn run_project_sync_with_activation(
    db: &AppDb,
    project_id: i64,
    home: Option<PathBuf>,
    auto_activate: bool,
) -> Result<SyncResult, String> {
    run_project_sync_pipeline(db, project_id, home, auto_activate, None, &|_| {})
}

pub(super) fn run_project_sync_pipeline(
    db: &AppDb,
    project_id: i64,
    home: Option<PathBuf>,
    auto_activate: bool,
    focus_repo: Option<i64>,
    observe: &dyn Fn(ProjectSyncObservation),
) -> Result<SyncResult, String> {
    // Explicit invocations and their claimed continuations need current refs
    // even when maintenance fetched this same checkout a moment ago.
    project_pass(
        db,
        project_id,
        home,
        auto_activate,
        focus_repo,
        true,
        observe,
    )
}

fn project_pass(
    db: &AppDb,
    project_id: i64,
    home: Option<PathBuf>,
    auto_activate: bool,
    focus_repo: Option<i64>,
    explicit: bool,
    observe: &dyn Fn(ProjectSyncObservation),
) -> Result<SyncResult, String> {
    let phase = |stage| observe(ProjectSyncObservation::Stage(stage));
    // F-000044 / T-000220: phase A of the shared repos (portfolio-wide) runs
    // first: it settles each shared repo's role -- and so which project it
    // belongs to and how its managed blocks render -- before anything below
    // reads or writes. Phase B (commit + push) follows the other steps.
    let git = crate::git_ops::check_git_available();
    phase(ProjectSyncStage::SharedRefs);
    let mut shared = sync::shared::run_phase_a_observed(
        db,
        git.as_ref(),
        Some(project_id),
        focus_repo,
        explicit,
        observe,
    );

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

    let mut c = SyncCounters::new();

    // T-000205 / T-000207: collect approved rule edits handed back in a repo's
    // own copy — FIRST, before anything renders, and across the WHOLE portfolio,
    // not just this project. `write_repo_skeletons` below overwrites
    // `docs/sdh_skills/` in this project's repos AND in every connected
    // microservice's server repo (another project), so a collection limited to
    // `all_repos`, or run any later, destroys an edit at the exact moment it was
    // about to be collected. An uptake is rendered everywhere by `refresh_rules`
    // itself: a rule belongs to the whole portfolio.
    phase(ProjectSyncStage::Docs);
    let claude_dir = home.as_ref().map(|h| h.join(".claude"));
    // T-000224: an owner's rule text taken as this install's canon in phase A
    // goes everywhere at once -- the contributor's other repos and ~/.claude.
    let scope = if shared.canon_changed.is_empty() {
        sync::RenderScope::UptakeOnly
    } else {
        sync::RenderScope::Everywhere
    };
    let rules = sync::refresh_rules(db, claude_dir.as_deref(), scope, None);
    c.extend(rules.errors);
    c.rules_taken = rules.taken;
    c.rules_lost = rules.lost;
    let quiet_conflicts = rules.quiet_conflicts;

    // 0.10.0 pre-phase: write project.md + CLAUDE.md section + .gitignore + .gitattributes to all repos.
    // 0.11.0 extends with todo.md + bug-reports.md skeletons.
    let tpl = load_skeleton_templates(db);

    for repo in &all_repos {
        let Some(path) = repo.local_path.as_deref() else {
            // B-000002: surface silently-skipped repos so user sees why project.md /
            // CLAUDE.md / .gitignore weren't written for this repo.
            if repo.role.as_deref() != Some(crate::models::CENTER) {
                report_no_local_path(db, &mut c, repo);
            }
            continue;
        };
        let base = Path::new(path);
        if sync::ensure_root_exists(base).is_err() {
            c.push(root_missing(repo));
            continue;
        }
        write_repo_skeletons(
            db,
            project_id,
            base,
            repo,
            &tpl,
            &quiet_conflicts,
            &shared,
            git.as_ref(),
            &mut c,
        );
    }
    for ms_id in &microservice_ids {
        let Ok(ms_server) = db.server_repo_of_microservice(*ms_id) else {
            c.push(no_server_repo(db, *ms_id));
            continue;
        };
        let Some(path) = ms_server.local_path.as_deref() else {
            report_no_local_path(db, &mut c, &ms_server);
            continue;
        };
        let base = Path::new(path);
        if sync::ensure_root_exists(base).is_err() {
            c.push(root_missing(&ms_server));
            continue;
        }
        write_repo_skeletons(
            db,
            *ms_id,
            base,
            &ms_server,
            &tpl,
            &quiet_conflicts,
            &shared,
            git.as_ref(),
            &mut c,
        );
    }

    // A project without a server (or a server without clients yet) is not an
    // error: the user knows their own project shape, and a warning on every
    // sync only trains them to ignore warnings. Owner's decision, 2026-10-19
    // ("no server - so what, who cares"); the "no client" case was softened
    // for the same reason earlier. Real delivery failures (connected
    // microservice or parent project without a server repo) still raise
    // MissingCounterpart. Codex only delivers between matching roles.
    if let Some(git) = git.as_ref() {
        let issues = c
            .exchange
            .prepare(db, git, project_id, &mut shared, explicit);
        c.extend(issues);
    }
    phase(ProjectSyncStage::Exchange);
    let project_type = db
        .get_project(project_id)
        .ok()
        .map(|p| p.project_type)
        .unwrap_or_else(|| "standard".to_string());

    if let Some(srv) = server {
        if srv.local_path.is_none() {
            report_no_local_path(db, &mut c, srv);
        }
        if let Some(ref srv_path) = srv.local_path {
            let srv_base = Path::new(srv_path);

            // B-001: guard — do not silently recreate a moved/deleted server folder.
            if sync::ensure_root_exists(srv_base).is_err() {
                c.push(root_missing(srv));
                phase(ProjectSyncStage::Publish);
                finish_shared(db, git.as_ref(), shared, &mut c, auto_activate);
                return Ok(finish_pass(db, project_id, explicit, c));
            }

            sync_client_to_server(db, srv, srv_base, &clients, git.as_ref(), &mut c);
            sync_server_to_microservice(
                db,
                srv,
                srv_base,
                &microservice_ids,
                false,
                git.as_ref(),
                &mut c,
            );
        }
    }

    // Reverse REQ direction from a microservice's own side: it pushes responses
    // to / pulls REQs from its parent consumers. Codex REQ channels are handled
    // separately (per-lane) by run_codex_req_channels below.
    if project_type == "microservice" {
        if let Some(ms_server) = server {
            sync_microservice_to_parents(db, project_id, ms_server, false, git.as_ref(), &mut c);
        }
    }

    // T-000165: codex broadcast — pull connected codices' svods into this
    // project, and (if this project is a codex) push its svod to consumers.
    run_codex_broadcast(db, project_id, &project_type, &mut c);

    // T-000175: codex REQ channels — per-lane (server↔server, admin↔admin)
    // consumer→codex REQ pairs, so an admin-only codex isn't server-blind.
    run_codex_req_channels(db, project_id, &project_type, &mut c);

    // T-000192: peer channels (InOutBox) — client<->client, server<->server and
    // explicitly linked cross-project pairs. Role-agnostic and independent of
    // project topology, so it runs after the hierarchical passes.
    run_peer_channels(db, project_id, &mut c);

    // T-000137: auto-commit synced cross-repo files in opted-in repos (portfolio-wide;
    // pathspec-scoped, so untouched repos and the dev's own WIP are no-ops).
    // F-000044: shared repos (phase A took them over) are committed and pushed
    // by `shared`, not by this block.
    phase(ProjectSyncStage::Publish);
    if let Some(git) = git.as_ref() {
        let issues = c.exchange.publish_neighbors(db, git);
        c.extend(issues);
    }
    let handled = shared.handled.clone();
    finish_shared(db, git.as_ref(), shared, &mut c, auto_activate);
    if let Some(git) = git {
        // The remote REQ lane may move an enrolled ref. Finish the
        // ordinary shared pass first so it does not publish from stale pins.
        for detail in sync::topology::remote_req::run_project(db, &git, project_id) {
            c.push(sync::topology::remote_req::issue(detail));
        }
        // The timer walks the projects one by one and commits the portfolio
        // once, after the last of them (T-000347).
        if explicit {
            phase(ProjectSyncStage::OtherRepos);
            autocommit_portfolio_repos(db, &git, &handled, false, &mut c);
        }
    }
    // v0.20.0: record sync event. SyncResult fields per models.rs — copied + responses + migrated
    let total_changes = (c.copied + c.responses + c.migrated) as i64;
    let _ = db.insert_sync_event(
        None,
        "project_sync",
        &chrono::Utc::now().to_rfc3339(),
        total_changes,
        Some(&format!(r#"{{"project_id":{}}}"#, project_id)),
    );

    Ok(finish_pass(db, project_id, explicit, c))
}

/// T-000334: the result of a pass, naming the skipped repos this sync was meant
/// to cover. Portfolio-wide steps also skip checkouts of unrelated projects;
/// those are nobody's loss here.
fn finish_pass(db: &AppDb, project_id: i64, explicit: bool, mut c: SyncCounters) -> SyncResult {
    let mut busy = std::mem::take(&mut c.busy);
    busy.append(&mut c.exchange.busy);
    let mut result = c.into_result();
    let deferred = |issue: &SyncIssue| issue.code == Code::SharedChronologyDeferred;
    result.complete = busy.is_empty() && !result.errors.iter().any(deferred);
    if !explicit || busy.is_empty() {
        return result;
    }
    let mut scope = local_req_git_neighbors(db, project_id);
    let own = db.list_repos_by_project(Some(project_id));
    scope.extend(own.unwrap_or_default().iter().map(|r| r.id));
    let microservices = db.list_project_microservices(project_id);
    for ms in microservices.unwrap_or_default() {
        scope.extend(db.server_repo_of_microservice(ms).map(|r| r.id));
    }
    result.busy = busy
        .into_iter()
        .filter(|id| scope.contains(id) || sync::shared::exchange::connected(db, project_id, *id))
        .filter_map(|id| db.get_repository(id).ok())
        .map(|repo| BusyRepo {
            id: repo.id,
            name: repo.display_name(),
        })
        .collect();
    result
}

#[cfg(test)]
pub(super) fn finish_rule_proposals(
    db: &AppDb,
    claude_dir: Option<&Path>,
) -> crate::commands::rule_proposals::AutoDecideOutcome {
    // Headless fixtures drive the work that the app dispatches after a sync.
    crate::commands::rule_proposals::auto_decide_rule_proposals(db, claude_dir)
}

/// T-000137: the portfolio-wide auto-commit pass, extracted for the
/// T-000243 review (thirteenth pass): every repo's eligibility read, fresh
/// binding re-read and the WHOLE commit now run under the per-repo policy
/// guard. This loop walks the whole portfolio, so a shared repo belonging
/// to ANOTHER project is not in `handled` — the fresh `is_shared_repo`
/// check under the same hold is what keeps phase B's commit path the only
/// one for it. The guard also serializes the commit against a concurrent
/// `disable_shared_mode` / repath on the same repo: `commit_paths_index_only`
/// builds its temp index from a `read-tree HEAD` snapshot, and without the
/// hold a disable's `.sdh/` deletion committed between that snapshot and
/// `git commit` would be resurrected by the stale index — the deletion
/// would look pushed while `.sdh/` stayed on origin with no retry marker.
fn autocommit_portfolio_repos(
    db: &AppDb,
    git: &crate::git_ops::GitBinary,
    handled: &std::collections::HashSet<i64>,
    // T-000347: leave alone a repo where nothing has moved since the last look.
    automatic: bool,
    c: &mut SyncCounters,
) {
    match db.list_autocommit_repos() {
        Ok(repos) => {
            for (repo, branch) in repos {
                if handled.contains(&repo.id) {
                    continue;
                }
                let guard = sync::shared::specs_policy_guard(repo.id);
                let Ok(_guard) = guard.try_lock() else {
                    c.busy.insert(repo.id);
                    continue;
                };
                if sync::shared::is_shared_repo(db, repo.id) {
                    continue;
                }
                // Fresh binding: the list snapshot may predate a repath.
                let Ok(fresh) = db.get_repository(repo.id) else {
                    continue;
                };
                let Some(ref lp) = fresh.local_path else {
                    continue;
                };
                let path = Path::new(lp);
                if !crate::git_ops::is_git_repo(path) {
                    continue;
                }
                let key = automatic
                    .then(|| project_rest::repo_key(db, &fresh))
                    .flatten();
                if project_rest::commit_rests(db, repo.id, key) {
                    continue;
                }
                #[cfg(test)]
                autocommit_policy_probe(repo.id, path);
                let outcome = crate::sync::autocommit_bound_repo(db, &fresh, git, path, &branch);
                let idle = matches!(
                    outcome,
                    Ok(crate::git_ops::CommitOutcome::NothingToCommit
                        | crate::git_ops::CommitOutcome::WrongBranch { .. })
                );
                project_rest::settle_commit(db, repo.id, key.filter(|_| idle));
                match outcome {
                    Ok(crate::git_ops::CommitOutcome::Committed { .. }) => {
                        c.committed.push(repo.display_name());
                    }
                    // T-000198: a repo on another branch is repo state, not a
                    // sync failure — RepoDetail shows it beside the branch
                    // setting. Reporting it here repeated it on every sync of
                    // every project, since this loop walks the portfolio.
                    Ok(crate::git_ops::CommitOutcome::WrongBranch { .. }) => {}
                    Ok(crate::git_ops::CommitOutcome::NothingToCommit) => {}
                    Err(e) => c.push(
                        SyncIssue::new(Code::AutocommitFailed, repo.display_name()).detail(e),
                    ),
                }
            }
        }
        Err(e) => c.push(SyncIssue::lookup(lookup::AUTOCOMMIT_REPOS, "").detail(e)),
    }
}

// T-000243 review (thirteenth pass): a rendezvous fired inside
// `autocommit_portfolio_repos`'s guard hold, right before the commit —
// the concurrency test proves the policy guard is still held across the
// whole eligibility+commit section (a lifecycle writer on the same repo
// cannot interleave) and that a shared repo is skipped on FRESH state.
// Matched by (repo id, repo root); fires once.
#[cfg(test)]
struct AutocommitPolicyProbe {
    entered: std::sync::mpsc::Sender<i64>,
    release: std::sync::mpsc::Receiver<i64>,
}

#[cfg(test)]
static AUTOCOMMIT_POLICY_PROBES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<(i64, PathBuf), AutocommitPolicyProbe>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn install_autocommit_policy_probe(
    repo: i64,
    root: &Path,
    entered: std::sync::mpsc::Sender<i64>,
    release: std::sync::mpsc::Receiver<i64>,
) {
    let cell = AUTOCOMMIT_POLICY_PROBES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    cell.lock().unwrap().insert(
        (repo, root.to_path_buf()),
        AutocommitPolicyProbe { entered, release },
    );
}

#[cfg(test)]
fn autocommit_policy_probe(repo_id: i64, root: &Path) {
    let cell = AUTOCOMMIT_POLICY_PROBES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let probe = {
        let mut g = cell.lock().unwrap();
        g.remove(&(repo_id, root.to_path_buf()))
    };
    if let Some(p) = probe {
        let _ = p.entered.send(repo_id);
        let _ = p.release.recv();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::skills::test_support::hand_back_edit;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    // A local repo's canonical_folder_name falls back to its description
    // (github_name is NULL for local repos), so the display_name passed here is
    // the folder name used in the REQ paths.
    fn make_db() -> AppDb {
        AppDb::new(PathBuf::from(":memory:")).unwrap()
    }

    // Policy locks are process-wide, unlike these tests' independent databases.
    // Move the first repo into a private id range before adding any dependent rows.
    fn first_repo(db: &AppDb, path: &Path, name: &str, project: i64, role: &str) -> i64 {
        let repo = db
            .insert_local_repository(&path.to_string_lossy(), name, Some(project), Some(role))
            .unwrap();
        db.bump_repo_id(repo.id)
    }

    #[test]
    fn center_project_sync_delivers_and_distinguishes_unset_and_missing_checkouts() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("portfolio.db");
        let db = AppDb::new(db_path.clone()).unwrap();
        let ordinary = db.create_project("Product", None, "standard").unwrap();
        let project = db
            .create_project("Support", None, crate::models::CENTER)
            .unwrap();
        assert!(db
            .list_repos_by_project(Some(project.id))
            .unwrap()
            .is_empty());
        let repo = db
            .upsert_repository("owner/support", None, None, None, None, None)
            .unwrap();
        let center = db.bump_repo_id(repo.id);
        db.assign_repository(center, Some(ordinary.id), Some("tool"))
            .unwrap();
        db.assign_repository(center, Some(project.id), Some("tool"))
            .unwrap();
        let peer = db
            .upsert_repository("owner/notes", None, None, None, None, None)
            .unwrap();
        let peer = db.bump_repo_id(peer.id);
        db.add_peer_link(center, peer).unwrap();

        let support = temp.path().join("support");
        let notes = temp.path().join("notes");
        let missing = temp.path().join("missing");
        fs::create_dir(&support).unwrap();
        fs::create_dir(&notes).unwrap();

        for (id, label, other_id, other_path) in [
            (center, "support", peer, &notes),
            (peer, "notes", center, &support),
        ] {
            db.set_repo_local_path(other_id, other_path.to_str())
                .unwrap();
            db.set_repo_local_path(id, None).unwrap();
            let pending = run_project_sync_in(&db, project.id, None).unwrap();
            assert!(!pending
                .errors
                .iter()
                .any(|e| matches!(e.code, Code::NoLocalPath | Code::RootMissing)));

            db.set_repo_local_path(id, missing.to_str()).unwrap();
            let configured = run_project_sync_in(&db, project.id, None).unwrap();
            assert!(configured
                .errors
                .iter()
                .any(|e| e.code == Code::RootMissing && e.subject == label));
            assert!(!missing.exists());
        }

        db.set_repo_local_path(peer, notes.to_str()).unwrap();
        for (root, remote, name) in [
            (&support, "notes", "NOTE-001.md"),
            (&notes, "support", "NOTE-002.md"),
        ] {
            let outbox = sync::outbox_dir(root, remote);
            fs::create_dir_all(&outbox).unwrap();
            fs::write(outbox.join(name), name).unwrap();
        }
        drop(db);
        let db = AppDb::new(db_path).unwrap();
        run_project_sync_in(&db, project.id, None).unwrap();
        assert_eq!(
            fs::read_to_string(sync::inbox_dir(&notes, "support").join("NOTE-001.md")).unwrap(),
            "NOTE-001.md"
        );
        assert_eq!(
            fs::read_to_string(sync::inbox_dir(&support, "notes").join("NOTE-002.md")).unwrap(),
            "NOTE-002.md"
        );
    }

    /// T-000205 end-to-end, through the real orchestrator: an agent hands a rule
    /// back in its own copy, and one sync turns that into portfolio canon.
    ///
    /// The ordering is the point. `write_repo_skeletons` re-renders
    /// `docs/sdh_skills/` unconditionally later in this very pass, so if the
    /// collection ran anywhere after it, the edit would be gone before anyone
    /// looked at it — and the failure would be silent, which is why this is
    /// tested against the orchestrator rather than against the collector alone.
    #[test]
    fn test_approved_rule_is_collected_before_the_render_overwrites_it() {
        let db_dir = TempDir::new().unwrap();
        let db = AppDb::new(db_dir.path().join("test.db")).unwrap();
        crate::template_seeder::seed_bundled_templates(&db).unwrap();

        let home = TempDir::new().unwrap();
        let repo_dir = TempDir::new().unwrap();
        let project = db.create_project("P", None, "standard").unwrap();
        first_repo(&db, repo_dir.path(), "handback", project.id, "tool");

        // The repo already carries its rendered copies, as any synced repo does.
        sync::render_skills_to_repo(&db, repo_dir.path()).unwrap();
        let skills = repo_dir.path().join("docs").join("sdh_skills");
        let name = "sdh-debugging";
        let copy = skills.join(format!("{}.md", name));
        let marker = skills.join(format!("{}.md.approved", name));
        let edited = hand_back_edit(repo_dir.path(), name);

        let result = run_project_sync_in(&db, project.id, Some(home.path().to_path_buf())).unwrap();

        assert_eq!(result.rules_taken, vec![name.to_string()]);
        assert_eq!(
            db.get_template_file("_global", &format!("skill.{}.md.tmpl", name))
                .unwrap()
                .unwrap()
                .content,
            edited,
            "the handed-back text became the rule"
        );
        assert_eq!(
            fs::read_to_string(&copy).unwrap(),
            edited,
            "the later render in the same pass must not have clobbered it"
        );
        assert!(
            !marker.exists(),
            "marker cleared, so the next sync does not take the same text up again"
        );
        assert_eq!(
            fs::read_to_string(
                home.path()
                    .join(".claude")
                    .join("skills")
                    .join(name)
                    .join("SKILL.md")
            )
            .unwrap(),
            edited,
            "and the user-level skills were refreshed in the same pass"
        );
    }

    /// Owner's decision 2026-10-19: a standard project with no server repo is
    /// not an error. The rest of the pass still runs (skeletons are written to
    /// the repos it does have), it just raises no MissingCounterpart.
    #[test]
    fn test_standard_project_without_server_raises_no_missing_counterpart() {
        let db_dir = TempDir::new().unwrap();
        let db = AppDb::new(db_dir.path().join("test.db")).unwrap();
        crate::template_seeder::seed_bundled_templates(&db).unwrap();

        let home = TempDir::new().unwrap();
        let repo_dir = TempDir::new().unwrap();
        let project = db.create_project("NoServer", None, "standard").unwrap();
        first_repo(&db, repo_dir.path(), "only-tool", project.id, "tool");

        let result = run_project_sync_in(&db, project.id, Some(home.path().to_path_buf())).unwrap();

        assert!(
            !result
                .errors
                .iter()
                .any(|e| e.code == crate::models::SyncIssueCode::MissingCounterpart),
            "no server is not an error: {:?}",
            result.errors
        );
        assert!(
            repo_dir.path().join("docs").join("sdh_skills").is_dir(),
            "the rest of the pass still ran for the repo that exists"
        );
    }

    // ── T-000231: an un-cloned foreign repo is not reported ─────────────────

    fn contributor_project(db: &AppDb, dir: &Path, others: &[(&str, &str)]) -> i64 {
        db.set_setting("github_login", "helper").unwrap();
        let p = db.create_project("Shared", None, "standard").unwrap();
        let mine = first_repo(db, dir, "tool", p.id, "tool");
        db.set_shared_role(mine, Some("contributor")).unwrap();
        for (gh, role) in others {
            let r = db
                .upsert_repository(gh, None, None, None, None, None)
                .unwrap();
            db.assign_repository(r.id, Some(p.id), Some(role)).unwrap();
        }
        p.id
    }

    fn no_path_subjects(r: &SyncResult) -> Vec<String> {
        r.errors
            .iter()
            .filter(|e| e.code == Code::NoLocalPath)
            .map(|e| e.subject.clone())
            .collect()
    }

    #[test]
    fn test_contributor_project_does_not_report_an_uncloned_foreign_repo() {
        let (db, _db_dir, home) = seeded_db();
        let dir = TempDir::new().unwrap();
        let pid = contributor_project(&db, dir.path(), &[("owner/web", "server")]);
        let r = run_project_sync_in(&db, pid, Some(home.path().to_path_buf())).unwrap();
        assert!(no_path_subjects(&r).is_empty(), "{:?}", r.errors);
    }

    #[test]
    fn test_contributor_project_still_reports_its_own_repo_without_a_path() {
        let (db, _db_dir, home) = seeded_db();
        let dir = TempDir::new().unwrap();
        let pid = contributor_project(&db, dir.path(), &[("helper/api", "server")]);
        let r = run_project_sync_in(&db, pid, Some(home.path().to_path_buf())).unwrap();
        assert_eq!(no_path_subjects(&r).len(), 1, "{:?}", r.errors);
    }

    #[test]
    fn test_ordinary_project_still_reports_a_foreign_repo_without_a_path() {
        let (db, _db_dir, home) = seeded_db();
        let dir = TempDir::new().unwrap();
        db.set_setting("github_login", "helper").unwrap();
        let p = db.create_project("Plain", None, "standard").unwrap();
        first_repo(&db, dir.path(), "tool", p.id, "tool");
        let r = db
            .upsert_repository("owner/web", None, None, None, None, None)
            .unwrap();
        db.assign_repository(r.id, Some(p.id), Some("server"))
            .unwrap();
        let res = run_project_sync_in(&db, p.id, Some(home.path().to_path_buf())).unwrap();
        assert_eq!(no_path_subjects(&res).len(), 1, "{:?}", res.errors);
    }

    // ── T-000207: hand-backs are collected across the whole portfolio ───────

    /// A seeded, file-backed DB plus a sandbox home. The TempDir guards are
    /// returned so the files live as long as the test.
    fn seeded_db() -> (AppDb, TempDir, TempDir) {
        let db_dir = TempDir::new().unwrap();
        let db = AppDb::new(db_dir.path().join("test.db")).unwrap();
        crate::template_seeder::seed_bundled_templates(&db).unwrap();
        (db, db_dir, TempDir::new().unwrap())
    }

    fn rule_row(db: &AppDb, name: &str) -> crate::models::TemplateFile {
        db.get_template_file("_global", &format!("skill.{}.md.tmpl", name))
            .unwrap()
            .unwrap()
    }

    fn copy_of(repo: &Path, name: &str) -> String {
        fs::read_to_string(
            repo.join("docs")
                .join("sdh_skills")
                .join(format!("{}.md", name)),
        )
        .unwrap()
    }

    fn marker_of(repo: &Path, name: &str) -> PathBuf {
        repo.join("docs")
            .join("sdh_skills")
            .join(format!("{}.md.approved", name))
    }

    /// The live failure behind T-000207: project A's uptake re-rendered every
    /// repo in the portfolio, wiping an edit still pending in project B, while
    /// B's marker survived to "take up" the canonical text on B's next sync.
    #[test]
    fn test_uptake_in_one_project_keeps_a_pending_edit_in_another() {
        let (db, _db_dir, home) = seeded_db();
        let a_dir = TempDir::new().unwrap();
        let b_dir = TempDir::new().unwrap();
        let pa = db.create_project("A", None, "standard").unwrap();
        let pb = db.create_project("B", None, "standard").unwrap();
        first_repo(&db, a_dir.path(), "alpha", pa.id, "tool");
        db.insert_local_repository(
            &b_dir.path().to_string_lossy(),
            "beta",
            Some(pb.id),
            Some("tool"),
        )
        .unwrap();
        sync::render_skills_to_repo(&db, a_dir.path()).unwrap();
        sync::render_skills_to_repo(&db, b_dir.path()).unwrap();
        let a_text = hand_back_edit(a_dir.path(), "sdh-debugging");
        let b_text = hand_back_edit(b_dir.path(), "sdh-retro");

        let result = run_project_sync_in(&db, pa.id, Some(home.path().to_path_buf())).unwrap();

        assert_eq!(rule_row(&db, "sdh-debugging").content, a_text);
        assert_eq!(
            rule_row(&db, "sdh-retro").content,
            b_text,
            "project B's pending edit became the rule instead of being wiped"
        );
        assert_eq!(copy_of(b_dir.path(), "sdh-retro"), b_text);
        assert!(!marker_of(b_dir.path(), "sdh-retro").exists());
        assert_eq!(
            result.rules_taken,
            vec!["sdh-debugging".to_string(), "sdh-retro".to_string()]
        );
    }

    /// `write_repo_skeletons` also renders the server repo of every connected
    /// microservice — a repo of ANOTHER project. The portfolio collection has
    /// to run before it, or a hand-back pending there is overwritten in place.
    #[test]
    fn test_collection_runs_before_the_skeleton_render_of_a_connected_microservice() {
        let (db, _db_dir, home) = seeded_db();
        let srv_dir = TempDir::new().unwrap();
        let ms_dir = TempDir::new().unwrap();
        let p = db.create_project("P", None, "standard").unwrap();
        let ms = db.create_project("M", None, "microservice").unwrap();
        first_repo(&db, srv_dir.path(), "srv", p.id, "server");
        db.insert_local_repository(
            &ms_dir.path().to_string_lossy(),
            "ms-srv",
            Some(ms.id),
            Some("server"),
        )
        .unwrap();
        db.connect_microservice(p.id, ms.id).unwrap();
        sync::render_skills_to_repo(&db, ms_dir.path()).unwrap();
        let edited = hand_back_edit(ms_dir.path(), "sdh-debugging");

        let result = run_project_sync_in(&db, p.id, Some(home.path().to_path_buf())).unwrap();

        assert_eq!(rule_row(&db, "sdh-debugging").content, edited);
        assert_eq!(copy_of(ms_dir.path(), "sdh-debugging"), edited);
        assert!(!marker_of(ms_dir.path(), "sdh-debugging").exists());
        assert_eq!(result.rules_taken, vec!["sdh-debugging".to_string()]);
    }

    /// T-000198: in a sync that takes a rule up, `refresh_rules` renders every
    /// repo (reporting held copies) and the skeleton pass renders this project's
    /// repos again. A held copy must still be reported once per pass.
    #[test]
    fn test_held_copy_is_reported_once_in_an_uptake_sync() {
        let (db, _db_dir, home) = seeded_db();
        let a_dir = TempDir::new().unwrap();
        let b_dir = TempDir::new().unwrap();
        let c_dir = TempDir::new().unwrap();
        let p = db.create_project("P", None, "standard").unwrap();
        first_repo(&db, a_dir.path(), "alpha", p.id, "tool");
        // Two GitHub repos of different owners sharing a last segment: their
        // held copies are distinct and must not merge into one line.
        for (dir, gh) in [(&b_dir, "a/foo"), (&c_dir, "b/foo")] {
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO repositories (github_name, local_path, project_id, role) VALUES (?1, ?2, ?3, 'tool')",
                    rusqlite::params![gh, dir.path().to_string_lossy(), p.id],
                )
                .unwrap();
        }
        for dir in [&a_dir, &b_dir, &c_dir] {
            sync::render_skills_to_repo(&db, dir.path()).unwrap();
        }
        // An uptake, so the refresh renders everywhere...
        hand_back_edit(a_dir.path(), "sdh-debugging");
        // ...and a conflict (different text per repo), so every copy is held.
        for dir in [&a_dir, &b_dir, &c_dir] {
            hand_back_edit(dir.path(), "sdh-retro");
        }

        let result = run_project_sync_in(&db, p.id, Some(home.path().to_path_buf())).unwrap();

        assert_eq!(result.rules_taken, vec!["sdh-debugging".to_string()]);
        let held: Vec<_> = result
            .errors
            .iter()
            .filter(|e| e.code == Code::RuleHeld)
            .collect();
        assert_eq!(held.len(), 3, "one per held copy: {:?}", held);
    }

    /// T-000206: a conflict is reported by the project sync that opens it —
    /// the conflict itself and every held copy — and by none after it. The
    /// skeleton render is the second reader of held copies in a project sync,
    /// so it has to honour the quiet list as well.
    #[test]
    fn test_a_conflict_is_quiet_on_the_second_project_sync() {
        let (db, _db_dir, home) = seeded_db();
        let dirs = [TempDir::new().unwrap(), TempDir::new().unwrap()];
        let p = db.create_project("P", None, "standard").unwrap();
        first_repo(&db, dirs[0].path(), "r0", p.id, "tool");
        db.insert_local_repository(
            &dirs[1].path().to_string_lossy(),
            "r1",
            Some(p.id),
            Some("tool"),
        )
        .unwrap();
        for dir in &dirs {
            sync::render_skills_to_repo(&db, dir.path()).unwrap();
            hand_back_edit(dir.path(), "sdh-retro");
        }
        let count = |result: &SyncResult, code: Code| {
            result.errors.iter().filter(|e| e.code == code).count()
        };

        let first = run_project_sync_in(&db, p.id, Some(home.path().to_path_buf())).unwrap();
        let second = run_project_sync_in(&db, p.id, Some(home.path().to_path_buf())).unwrap();

        assert_eq!(count(&first, Code::RuleConflict), 1, "{:?}", first.errors);
        assert_eq!(count(&first, Code::RuleHeld), 2, "{:?}", first.errors);
        assert_eq!(count(&second, Code::RuleConflict), 0, "{:?}", second.errors);
        assert_eq!(count(&second, Code::RuleHeld), 0, "{:?}", second.errors);
        for dir in &dirs {
            assert!(dir
                .path()
                .join("docs/sdh_skills/sdh-retro.md.conflict")
                .exists());
        }
    }

    /// T-000198 review: a flat REQ on the microservice side with no matching
    /// parent copy is left in place on every sync of the parent. It must reach
    /// the owner as a code of its own, not as an English sentence in `detail`.
    #[test]
    fn test_case_c_stale_flat_file_is_reported_left_in_place() {
        let (db, _db_dir, home) = seeded_db();
        let srv_dir = TempDir::new().unwrap();
        let ms_dir = TempDir::new().unwrap();
        let p = db.create_project("P", None, "standard").unwrap();
        let ms = db.create_project("M", None, "microservice").unwrap();
        first_repo(&db, srv_dir.path(), "srv", p.id, "server");
        db.insert_local_repository(
            &ms_dir.path().to_string_lossy(),
            "ms-srv",
            Some(ms.id),
            Some("server"),
        )
        .unwrap();
        db.connect_microservice(p.id, ms.id).unwrap();
        let flat = ms_dir.path().join("docs").join("server-requirements");
        fs::create_dir_all(&flat).unwrap();
        fs::write(flat.join("REQ-009_stale.md"), "orphan").unwrap();

        let result = run_project_sync_in(&db, p.id, Some(home.path().to_path_buf())).unwrap();

        let issue = result
            .errors
            .iter()
            .find(|e| e.subject == "REQ-009_stale.md")
            .unwrap_or_else(|| panic!("no issue for the stale file: {:?}", result.errors));
        assert_eq!(issue.code, Code::MigrationLeftInPlace, "{:?}", issue);
        assert_eq!(issue.detail, None, "no prose in detail: {:?}", issue);
        assert!(flat.join("REQ-009_stale.md").exists(), "left in place");
    }

    /// T-000198: a repo whose checkout is on another branch than its configured
    /// auto-commit branch is repo state (shown in RepoDetail), not a sync error.
    /// The auto-commit loop walks the whole portfolio, so as an error it was
    /// repeated on every sync of every project.
    #[test]
    fn test_autocommit_on_another_branch_is_not_a_sync_issue() {
        let (db, _db_dir, home) = seeded_db();
        let dir = TempDir::new().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?}: {:?}", args, out);
        };
        git(&["init", "-q"]);
        git(&["symbolic-ref", "HEAD", "refs/heads/dev"]);
        git(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        let p = db.create_project("P", None, "standard").unwrap();
        let id = first_repo(&db, dir.path(), "wb", p.id, "server");
        db.set_autocommit_branch(id, Some("master")).unwrap();

        let result = run_project_sync_in(&db, p.id, Some(home.path().to_path_buf())).unwrap();

        assert!(
            !result
                .errors
                .iter()
                .any(|e| e.code == Code::AutocommitFailed),
            "{:?}",
            result.errors
        );
        // The WrongBranch path was really taken: the sync wrote tracked
        // candidates (the managed .gitignore), yet nothing was committed.
        assert!(result.committed.is_empty());
        assert!(dir.path().join(".gitignore").exists());
        let head = std::process::Command::new("git")
            .args(["rev-list", "--count", "HEAD"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&head.stdout).trim(),
            "1",
            "no new commit"
        );
        let status = std::process::Command::new("git")
            .args(["status", "--porcelain", "--", ".gitignore"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "the managed file is still uncommitted"
        );
    }

    /// T-000243 review (thirteenth pass): a git repo on `dev` with one
    /// uncommitted cross-repo file, registered for auto-commit. Returns
    /// the repo id.
    fn autocommit_fixture(db: &AppDb, dir: &Path, shared: bool) -> i64 {
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?}: {:?}", args, out);
        };
        git(&["init", "-q"]);
        git(&["symbolic-ref", "HEAD", "refs/heads/dev"]);
        git(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        let api = dir.join("docs").join("server-api");
        fs::create_dir_all(&api).unwrap();
        fs::write(api.join("api.md"), "# api\n").unwrap();
        let project = db.create_project("P", None, "standard").unwrap();
        let id = first_repo(db, dir, "ac", project.id, "tool");
        db.set_autocommit_branch(id, Some("dev")).unwrap();
        if shared {
            db.set_shared_mode(id, true).unwrap();
        }
        id
    }

    fn autocommit_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?}: {:?}", args, out);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_manual_sync_names_only_its_own_busy_repos() {
        let db = std::sync::Arc::new(make_db());
        let tmp = TempDir::new().unwrap();
        let app = db.create_project("App", None, "standard").unwrap().id;
        let ms = db.create_project("Ms", None, "microservice").unwrap().id;
        let far = db.create_project("Far", None, "standard").unwrap().id;
        db.connect_microservice(app, ms).unwrap();
        // No `.git`: only the skeleton and auto-commit steps look at these.
        let add = |name: &str, project: i64, role: &str| {
            let root = tmp.path().join(name);
            fs::create_dir(&root).unwrap();
            let id = first_repo(&db, &root, name, project, role);
            db.set_autocommit_branch(id, Some("dev")).unwrap();
            id
        };
        let own = add("own", app, "server");
        let service = add("service", ms, "server");
        let peer = add("peer", far, "server");
        let unrelated = add("unrelated", far, "tool");
        db.add_peer_link(own, peer).unwrap();
        let guards = [own, service, peer, unrelated].map(sync::shared::specs_policy_guard);
        let sync = |explicit: bool| {
            let db = db.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let r = project_pass(&db, app, None, false, None, explicit, &|_| {}).unwrap();
                tx.send(r).unwrap();
            });
            rx.recv_timeout(std::time::Duration::from_secs(60))
                .expect("a sync must not wait for a busy repo")
        };
        let holds = guards.each_ref().map(|g| g.lock().unwrap());
        let manual = sync(true);
        let automatic = sync(false);
        drop(holds);
        let mut names: Vec<_> = manual.busy.iter().map(|b| b.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["own", "peer", "service"]);
        assert!(!manual.busy.iter().any(|b| b.id == unrelated));
        assert!(automatic.busy.is_empty(), "{:?}", automatic.busy);

        // The early exit reports through the same place.
        fs::remove_dir_all(tmp.path().join("own")).unwrap();
        let holds = guards.each_ref().map(|g| g.lock().unwrap());
        let early = sync(true);
        drop(holds);
        let names: Vec<_> = early.busy.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["service"]);
        assert!(sync(true).busy.is_empty());
    }

    #[test]
    fn skeletons_and_autocommit_each_name_a_busy_repo() {
        let db = make_db();
        let project = db.create_project("P", None, "standard").unwrap();
        let dir = TempDir::new().unwrap();
        let id = first_repo(&db, dir.path(), "busy", project.id, "tool");
        db.set_autocommit_branch(id, Some("dev")).unwrap();
        let guard = sync::shared::specs_policy_guard(id);
        let hold = guard.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let base = dir.path().to_path_buf();
        let job = std::thread::spawn(move || {
            let repo = db.get_repository(id).unwrap();
            let mut skeletons = SyncCounters::new();
            write_repo_skeletons(
                &db,
                project.id,
                &base,
                &repo,
                &load_skeleton_templates(&db),
                &[],
                &sync::shared::SharedSync::empty(),
                None,
                &mut skeletons,
            );
            let git = crate::git_ops::check_git_available().expect("git available");
            let mut autocommit = SyncCounters::new();
            autocommit_portfolio_repos(&db, &git, &Default::default(), false, &mut autocommit);
            tx.send((skeletons.busy, autocommit.busy)).unwrap();
        });
        let skipped = rx.recv_timeout(std::time::Duration::from_secs(30));
        drop(hold);
        job.join().unwrap();
        let only = BTreeSet::from([id]);
        assert_eq!(skipped.unwrap(), (only.clone(), only));
    }

    /// T-000347: the timer syncs project after project; what they left in the
    /// portfolio is committed once, by the step that closes the run.
    #[test]
    #[ignore = "spawns git: slow on Windows, run with --include-ignored (CI does)"]
    fn automatic_passes_leave_the_commit_to_the_end_of_the_run() {
        let db = make_db();
        let dir = TempDir::new().unwrap();
        let id = autocommit_fixture(&db, dir.path(), false);
        let project = db.get_repository(id).unwrap().project_id.unwrap();
        let committed = || {
            let files = ["ls-tree", "-r", "--name-only", "HEAD", "docs/server-api"];
            autocommit_git(dir.path(), &files)
        };
        project_pass(&db, project, None, false, None, false, &|_| {}).unwrap();
        assert_eq!(committed(), "");
        let closed = commit_synced_files(&db);
        assert!(closed.errors.is_empty(), "{:?}", closed.errors);
        assert_eq!(closed.committed.len(), 1);
        assert_eq!(committed(), "docs/server-api/api.md");
    }

    #[test]
    fn an_unchanged_project_rests_until_something_it_reads_moves() {
        let db = make_db();
        crate::template_seeder::seed_bundled_templates(&db).unwrap();
        let dir = TempDir::new().unwrap();
        let id = autocommit_fixture(&db, dir.path(), false);
        let project = db.get_repository(id).unwrap().project_id.unwrap();
        let far = db.create_project("Far", None, "standard").unwrap().id;
        let add = |name: &str| {
            let dir = TempDir::new().unwrap();
            let id = first_repo(&db, dir.path(), name, far, "tool");
            (id, dir)
        };
        let (peer, peer_dir) = add("peer");
        let (_, stranger_dir) = add("stranger");
        db.add_peer_link(id, peer).unwrap();
        let ran = || {
            let ran = std::cell::Cell::new(false);
            let result = automatic_pass(&db, project, None, &|_| ran.set(true)).unwrap();
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            ran.get()
        };
        // The first pass writes the skeletons, so another one checks its result.
        let settled = || (0..3).any(|_| !ran());
        assert!(ran());
        assert!(settled());

        let note = dir.path().join("docs/note.md");
        let changes: [(&str, &dyn Fn()); 6] = [
            ("a document", &|| fs::write(&note, "one\n").unwrap()),
            ("the same document", &|| {
                fs::write(&note, "three\n").unwrap()
            }),
            ("a commit", &|| {
                autocommit_git(dir.path(), &["add", "docs/note.md"]);
                let user = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
                let commit = ["commit", "-qm", "note"];
                autocommit_git(dir.path(), &[&user[..], &commit[..]].concat());
            }),
            ("a neighbour's file", &|| {
                fs::create_dir_all(peer_dir.path().join("docs")).unwrap();
                fs::write(peer_dir.path().join("docs/api.md"), "# api\n").unwrap();
            }),
            ("the name of the project", &|| {
                let conn = db.conn.lock().unwrap();
                conn.execute("UPDATE projects SET name = 'Q' WHERE id = ?1", [project])
                    .unwrap();
            }),
            ("a rule", &|| {
                let conn = db.conn.lock().unwrap();
                conn.execute(
                    "INSERT INTO settings (key, value) VALUES ('rule_fork_canon', '{}')",
                    [],
                )
                .unwrap();
            }),
        ];
        for (what, change) in changes {
            change();
            assert!(ran(), "{what} has to be noticed");
            assert!(settled(), "{what}");
        }
        fs::write(stranger_dir.path().join("README.md"), "not linked\n").unwrap();
        assert!(!ran(), "an unrelated repository");

        // A pass that skipped a busy repository is not the last word.
        fs::write(&note, "four\n").unwrap();
        let guard = sync::shared::specs_policy_guard(id);
        let hold = guard.lock().unwrap();
        let skipped = automatic_pass(&db, project, None, &|_| {}).unwrap();
        assert!(!skipped.complete);
        drop(hold);
        assert!(ran());
        assert!(settled());
    }

    #[test]
    fn a_running_claude_code_does_not_keep_projects_awake() {
        let db = make_db();
        let project = db.create_project("P", None, "standard").unwrap().id;
        let home = TempDir::new().unwrap();
        let claude = home.path().join(".claude");
        let skill = claude.join("skills/sdh-debugging");
        fs::create_dir_all(&skill).unwrap();
        let key = || project_rest::project_key(&db, project, Some(home.path())).unwrap();
        let quiet = key();
        fs::write(claude.join("status-cache.json"), "{}").unwrap();
        assert_eq!(key(), quiet, "somebody else's file");
        fs::write(claude.join("CLAUDE.md"), "# Rules\n").unwrap();
        let rules = key();
        assert_ne!(rules, quiet, "the global rules");
        fs::write(skill.join("SKILL.md"), "# Debugging\n").unwrap();
        assert_ne!(key(), rules, "a rule");
    }

    #[test]
    fn a_repository_with_nothing_to_commit_is_left_alone() {
        let db = make_db();
        let dir = TempDir::new().unwrap();
        let id = autocommit_fixture(&db, dir.path(), false);
        let looked = || {
            let key = project_rest::repo_key(&db, &db.get_repository(id).unwrap());
            assert!(key.is_some());
            !project_rest::commit_rests(&db, id, key)
        };
        assert_eq!(commit_synced_files(&db).committed.len(), 1);
        assert!(looked(), "a commit is followed by another look");
        // On Linux Git compares times in whole seconds, and rewrites the index
        // for as long as a file in it is from the same second.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let settled = (0..2).any(|_| {
            assert!(commit_synced_files(&db).committed.is_empty());
            !looked()
        });
        assert!(settled);
        let api = dir.path().join("docs/server-api/api.md");
        fs::write(api, "# api, second edition\n").unwrap();
        assert!(looked());
        assert_eq!(commit_synced_files(&db).committed.len(), 1);
    }

    /// T-000243 review (thirteenth pass): the portfolio autocommit loop
    /// walks EVERY project, so `handled` cannot see a shared repo owned by
    /// another project. The fresh `is_shared_repo` check under the guard
    /// is what keeps phase B's commit path the only one for it — the
    /// cross-repo file must stay uncommitted here.
    #[test]
    fn a_shared_repo_is_skipped_by_the_portfolio_autocommit() {
        let db = make_db();
        let dir = TempDir::new().unwrap();
        autocommit_fixture(&db, dir.path(), true);
        let git = crate::git_ops::check_git_available().expect("git available");
        let mut c = SyncCounters::new();
        autocommit_portfolio_repos(&db, &git, &std::collections::HashSet::new(), false, &mut c);
        assert!(c.committed.is_empty(), "{:?}", c.committed);
        assert_eq!(
            autocommit_git(dir.path(), &["ls-files", "--", "docs/server-api/api.md"]),
            "",
            "a shared repo's cross-repo files belong to phase B, not autocommit"
        );
    }

    /// T-000243 review (thirteenth pass): the eligibility read, the fresh
    /// binding and the whole commit run under the per-repo policy guard —
    /// the probe parks the pass inside that hold and the guard must still
    /// be taken, so a disable / repath on the same repo cannot interleave
    /// between the temp index's HEAD snapshot and `git commit`.
    #[test]
    fn the_autocommit_commit_runs_under_the_policy_guard() {
        let db = make_db();
        let dir = TempDir::new().unwrap();
        let repo_id = autocommit_fixture(&db, dir.path(), false);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
        install_autocommit_policy_probe(repo_id, dir.path(), entered_tx, release_rx);
        let git = crate::git_ops::check_git_available().expect("git available");
        let c = std::thread::scope(|s| {
            let worker = s.spawn(|| {
                let mut c = SyncCounters::new();
                autocommit_portfolio_repos(
                    &db,
                    &git,
                    &std::collections::HashSet::new(),
                    false,
                    &mut c,
                );
                c
            });
            // Record first, release and join, THEN assert — a panic inside
            // the scope (a timed-out rendezvous included) would leave the
            // worker parked on `release_rx` and `thread::scope` would never
            // join it (T-000243 review, fifteenth pass).
            let reached = entered_rx.recv_timeout(std::time::Duration::from_secs(30));
            let held = reached.is_ok().then(|| {
                sync::shared::specs_policy_guard(repo_id)
                    .try_lock()
                    .is_err()
            });
            let _ = release_tx.send(1);
            let c = worker.join().unwrap();
            let in_window = reached.expect("the autocommit probe never fired");
            assert_eq!(in_window, repo_id);
            assert!(
                held.expect("the probe never fired"),
                "the guard must be held across the whole commit"
            );
            c
        });
        assert_eq!(c.committed.len(), 1, "{:?}", c.committed);
        assert_eq!(
            autocommit_git(dir.path(), &["ls-files", "--", "docs/server-api/api.md"]),
            "docs/server-api/api.md",
            "the ordinary repo's cross-repo file was committed"
        );
    }

    /// A marker beside a copy that already equals the rule means the edit it
    /// stood for was lost before anyone collected it. Taking that up would
    /// report a success and mark an untouched rule as a fork.
    #[test]
    fn test_marker_beside_a_canonical_copy_is_reported_lost_not_taken() {
        let (db, _db_dir, home) = seeded_db();
        let dir = TempDir::new().unwrap();
        let p = db.create_project("P", None, "standard").unwrap();
        first_repo(&db, dir.path(), "lostrepo", p.id, "tool");
        sync::render_skills_to_repo(&db, dir.path()).unwrap();
        fs::write(marker_of(dir.path(), "sdh-debugging"), "").unwrap();

        let result = run_project_sync_in(&db, p.id, Some(home.path().to_path_buf())).unwrap();

        assert!(result.rules_taken.is_empty(), "{:?}", result.rules_taken);
        assert!(
            !rule_row(&db, "sdh-debugging").is_custom,
            "an untouched rule must not be marked as a fork"
        );
        assert!(!marker_of(dir.path(), "sdh-debugging").exists());
        assert_eq!(
            result.rules_lost,
            vec![format!("sdh-debugging ({})", dir.path().to_string_lossy())],
            "a local-only repo is labelled by its checkout path"
        );
    }

    /// T-000172: a REQ raised on a consumer for a connected codex is delivered to
    /// the codex's server-lane repo, and the codex's response comes back — the
    /// same parent↔microservice REQ round-trip, over a codex edge, with the
    /// api-contract propagation skipped.
    #[test]
    fn test_codex_req_roundtrip_and_api_skip() {
        let db = make_db();
        let consumer_dir = TempDir::new().unwrap();
        let codex_dir = TempDir::new().unwrap();
        let consumer_base = consumer_dir.path();
        let codex_base = codex_dir.path();

        // Consumer (standard) with a server repo; codex with a server-lane repo.
        let consumer = db.create_project("Consumer", None, "standard").unwrap();
        first_repo(
            &db,
            consumer_base,
            "consumer-backend",
            consumer.id,
            "server",
        );
        let codex = db.create_project("Practices", None, "codex").unwrap();
        db.insert_local_repository(
            codex_base.to_str().unwrap(),
            "practices-server",
            Some(codex.id),
            Some("server"),
        )
        .unwrap();
        db.connect_codex(consumer.id, codex.id).unwrap();

        // Consumer raises a REQ toward the codex (canonical folder = codex server
        // repo's name), and the codex happens to also have an api.md that must NOT
        // propagate (api-contract is skipped for codices).
        let consumer_req_dir = consumer_base
            .join("docs")
            .join("microservice-requirements")
            .join("practices-server");
        fs::create_dir_all(&consumer_req_dir).unwrap();
        fs::write(
            consumer_req_dir.join("REQ-001_add-retry-rule.md"),
            "Please add a retry idempotency rule.",
        )
        .unwrap();
        fs::create_dir_all(codex_base.join("docs")).unwrap();
        fs::write(
            codex_base.join("docs").join("api.md"),
            "not a real contract",
        )
        .unwrap();

        run_project_sync(&db, consumer.id).unwrap();

        // T-000190: REQ landed on the codex side under InOutBox/inbox/<consumer>/ —
        // the legacy seed above proves the pair migrates along the way.
        let codex_req = codex_base
            .join("docs")
            .join("InOutBox")
            .join("inbox")
            .join("consumer-backend")
            .join("REQ-001_add-retry-rule.md");
        assert!(
            codex_req.exists(),
            "consumer's REQ must be delivered to the codex's InOutBox inbox"
        );

        // api-contract was NOT propagated — no microservice-api inbox for the codex.
        assert!(
            !consumer_base
                .join("docs")
                .join("microservice-api")
                .join("Practices")
                .join("api.md")
                .exists(),
            "a codex must not push an api.md to the consumer"
        );

        // The codex answers in its inbox; next sync brings the response back
        // into the consumer's outbox.
        fs::write(
            codex_base
                .join("docs")
                .join("InOutBox")
                .join("inbox")
                .join("consumer-backend")
                .join("REQ-001_add-retry-rule.response.md"),
            "Added rules/retry.md — idempotency key now required.",
        )
        .unwrap();

        run_project_sync(&db, consumer.id).unwrap();

        let consumer_response = consumer_base
            .join("docs")
            .join("InOutBox")
            .join("outbox")
            .join("practices-server")
            .join("REQ-001_add-retry-rule.response.md");
        assert!(
            consumer_response.exists(),
            "the codex's response must be copied back to the consumer"
        );
    }

    /// T-000175: a REQ over the admin_client lane round-trips when the codex has
    /// ONLY an admin repo (no server repo). Proves the REQ channel follows lane
    /// edges, not the server anchor.
    #[test]
    fn test_codex_req_admin_lane_roundtrip() {
        let db = make_db();
        let consumer_dir = TempDir::new().unwrap();
        let codex_dir = TempDir::new().unwrap();
        let consumer_base = consumer_dir.path();
        let codex_base = codex_dir.path();

        let consumer = db.create_project("Consumer", None, "standard").unwrap();
        first_repo(
            &db,
            consumer_base,
            "consumer-admin",
            consumer.id,
            "admin_client",
        );
        let codex = db.create_project("Practices", None, "codex").unwrap();
        db.insert_local_repository(
            codex_base.to_str().unwrap(),
            "practices-admin",
            Some(codex.id),
            Some("admin_client"),
        )
        .unwrap();
        db.connect_codex(consumer.id, codex.id).unwrap();

        // Consumer raises a REQ toward the codex on the admin lane.
        let consumer_req_dir = consumer_base
            .join("docs")
            .join("microservice-requirements")
            .join("practices-admin");
        fs::create_dir_all(&consumer_req_dir).unwrap();
        fs::write(
            consumer_req_dir.join("REQ-001_admin-rule.md"),
            "Please add an admin-panel accessibility rule.",
        )
        .unwrap();

        run_project_sync(&db, consumer.id).unwrap();

        // REQ landed on the codex's admin repo under InOutBox/inbox/<consumer>/.
        let codex_req = codex_base
            .join("docs")
            .join("InOutBox")
            .join("inbox")
            .join("consumer-admin")
            .join("REQ-001_admin-rule.md");
        assert!(
            codex_req.exists(),
            "consumer's admin-lane REQ must be delivered to the codex's admin repo"
        );

        // Codex answers in its inbox; next sync brings it back.
        fs::write(
            codex_base
                .join("docs")
                .join("InOutBox")
                .join("inbox")
                .join("consumer-admin")
                .join("REQ-001_admin-rule.response.md"),
            "Added rules/admin-a11y.md.",
        )
        .unwrap();

        run_project_sync(&db, consumer.id).unwrap();

        let consumer_response = consumer_base
            .join("docs")
            .join("InOutBox")
            .join("outbox")
            .join("practices-admin")
            .join("REQ-001_admin-rule.response.md");
        assert!(
            consumer_response.exists(),
            "the codex's admin-lane response must be copied back to the consumer"
        );
    }

    /// T-000175: an admin-only codex must not cause a server-requirements folder
    /// in the consumer's server repo — the server lane has no codex counterpart,
    /// so only the admin edge delivers.
    #[test]
    fn test_codex_req_admin_only_no_server_folder() {
        let db = make_db();
        let consumer_srv_dir = TempDir::new().unwrap();
        let consumer_adm_dir = TempDir::new().unwrap();
        let codex_dir = TempDir::new().unwrap();
        let consumer_srv_base = consumer_srv_dir.path();
        let consumer_adm_base = consumer_adm_dir.path();
        let codex_base = codex_dir.path();

        let consumer = db.create_project("Consumer", None, "standard").unwrap();
        first_repo(
            &db,
            consumer_srv_base,
            "consumer-backend",
            consumer.id,
            "server",
        );
        db.insert_local_repository(
            consumer_adm_base.to_str().unwrap(),
            "consumer-admin",
            Some(consumer.id),
            Some("admin_client"),
        )
        .unwrap();
        let codex = db.create_project("Practices", None, "codex").unwrap();
        db.insert_local_repository(
            codex_base.to_str().unwrap(),
            "practices-admin",
            Some(codex.id),
            Some("admin_client"),
        )
        .unwrap();
        db.connect_codex(consumer.id, codex.id).unwrap();

        // REQ raised on the admin lane only.
        let consumer_req_dir = consumer_adm_base
            .join("docs")
            .join("microservice-requirements")
            .join("practices-admin");
        fs::create_dir_all(&consumer_req_dir).unwrap();
        fs::write(
            consumer_req_dir.join("REQ-010_admin-rule.md"),
            "Admin-only rule.",
        )
        .unwrap();

        run_project_sync(&db, consumer.id).unwrap();

        // Admin edge delivered.
        assert!(
            codex_base
                .join("docs")
                .join("InOutBox")
                .join("inbox")
                .join("consumer-admin")
                .join("REQ-010_admin-rule.md")
                .exists(),
            "admin-lane REQ must be delivered to the admin-only codex"
        );

        // No server-requirements folder was created in the consumer's server repo
        // for this codex (the server lane has no codex counterpart).
        assert!(
            !consumer_srv_base
                .join("docs")
                .join("server-requirements")
                .exists(),
            "an admin-only codex must not create a server-requirements folder in the consumer server repo"
        );
    }

    /// T-000175: server and admin lanes are independent REQ pairs — a REQ placed
    /// on one lane must not leak into the other lane's folders.
    #[test]
    fn test_codex_req_two_lanes_are_independent() {
        let db = make_db();
        let consumer_srv_dir = TempDir::new().unwrap();
        let consumer_adm_dir = TempDir::new().unwrap();
        let codex_srv_dir = TempDir::new().unwrap();
        let codex_adm_dir = TempDir::new().unwrap();
        let consumer_srv_base = consumer_srv_dir.path();
        let consumer_adm_base = consumer_adm_dir.path();
        let codex_srv_base = codex_srv_dir.path();
        let codex_adm_base = codex_adm_dir.path();

        let consumer = db.create_project("Consumer", None, "standard").unwrap();
        first_repo(
            &db,
            consumer_srv_base,
            "consumer-backend",
            consumer.id,
            "server",
        );
        db.insert_local_repository(
            consumer_adm_base.to_str().unwrap(),
            "consumer-admin",
            Some(consumer.id),
            Some("admin_client"),
        )
        .unwrap();
        let codex = db.create_project("Practices", None, "codex").unwrap();
        db.insert_local_repository(
            codex_srv_base.to_str().unwrap(),
            "practices-server",
            Some(codex.id),
            Some("server"),
        )
        .unwrap();
        db.insert_local_repository(
            codex_adm_base.to_str().unwrap(),
            "practices-admin",
            Some(codex.id),
            Some("admin_client"),
        )
        .unwrap();
        db.connect_codex(consumer.id, codex.id).unwrap();

        // REQ on the server edge.
        let consumer_srv_req_dir = consumer_srv_base
            .join("docs")
            .join("microservice-requirements")
            .join("practices-server");
        fs::create_dir_all(&consumer_srv_req_dir).unwrap();
        fs::write(
            consumer_srv_req_dir.join("REQ-100_server-rule.md"),
            "Server-lane rule.",
        )
        .unwrap();

        // REQ on the admin edge.
        let consumer_adm_req_dir = consumer_adm_base
            .join("docs")
            .join("microservice-requirements")
            .join("practices-admin");
        fs::create_dir_all(&consumer_adm_req_dir).unwrap();
        fs::write(
            consumer_adm_req_dir.join("REQ-200_admin-rule.md"),
            "Admin-lane rule.",
        )
        .unwrap();

        run_project_sync(&db, consumer.id).unwrap();

        // Each REQ landed only in its own lane's inbox.
        assert!(
            codex_srv_base
                .join("docs")
                .join("InOutBox")
                .join("inbox")
                .join("consumer-backend")
                .join("REQ-100_server-rule.md")
                .exists(),
            "server-lane REQ must land in the codex server repo"
        );
        assert!(
            codex_adm_base
                .join("docs")
                .join("InOutBox")
                .join("inbox")
                .join("consumer-admin")
                .join("REQ-200_admin-rule.md")
                .exists(),
            "admin-lane REQ must land in the codex admin repo"
        );

        // No cross-contamination between lanes.
        assert!(
            !codex_adm_base
                .join("docs")
                .join("InOutBox")
                .join("inbox")
                .join("consumer-backend")
                .join("REQ-100_server-rule.md")
                .exists(),
            "server-lane REQ must NOT appear in the admin repo"
        );
        assert!(
            !codex_srv_base
                .join("docs")
                .join("InOutBox")
                .join("inbox")
                .join("consumer-admin")
                .join("REQ-200_admin-rule.md")
                .exists(),
            "admin-lane REQ must NOT appear in the server repo"
        );
    }

    #[test]
    fn test_req_pair_client_to_server_on_unified_layout() {
        // T-000190 spec verification 2: REQ → response → impl-close rides the
        // unified layout end-to-end — `outbox/` authors, `inbox/` receives,
        // the receipt backflows, `.impl.md` tears down the triple on both.
        let db = make_db();
        let srv_dir = TempDir::new().unwrap();
        let cli_dir = TempDir::new().unwrap();
        let p = db.create_project("App", None, "standard").unwrap();
        first_repo(&db, srv_dir.path(), "srv", p.id, "server");
        db.insert_local_repository(
            cli_dir.path().to_str().unwrap(),
            "cli",
            Some(p.id),
            Some("client"),
        )
        .unwrap();

        run_project_sync(&db, p.id).unwrap();
        let cli_out = cli_dir.path().join("docs/InOutBox/outbox/srv");
        let srv_in = srv_dir.path().join("docs/InOutBox/inbox/cli");
        fs::write(cli_out.join("REQ-001_feat.md"), "please").unwrap();

        run_project_sync(&db, p.id).unwrap();
        assert_eq!(
            fs::read_to_string(srv_in.join("REQ-001_feat.md")).unwrap(),
            "please"
        );

        fs::write(srv_in.join("REQ-001_feat.response.md"), "implemented").unwrap();
        run_project_sync(&db, p.id).unwrap();
        assert_eq!(
            fs::read_to_string(cli_out.join("REQ-001_feat.response.md")).unwrap(),
            "implemented"
        );

        fs::write(cli_out.join("REQ-001_feat.impl.md"), "x").unwrap();
        let r = run_project_sync(&db, p.id).unwrap();
        assert!(r.auto_closed.contains(&"REQ-001_feat.md".to_string()));
        for d in [&cli_out, &srv_in] {
            assert!(!d.join("REQ-001_feat.md").exists());
            assert!(!d.join("REQ-001_feat.response.md").exists());
            assert!(!d.join("REQ-001_feat.impl.md").exists());
        }
    }

    #[test]
    fn test_peer_channel_linked_pair_end_to_end() {
        // T-000192: two linked client repos in one project. A full project sync
        // must create the channel on both sides, carry an outbox file into the
        // peer's inbox, and honour a `.done.md` teardown.
        let db = make_db();
        let a_dir = TempDir::new().unwrap();
        let b_dir = TempDir::new().unwrap();
        let other_dir = TempDir::new().unwrap();

        let p = db.create_project("Peers", None, "standard").unwrap();
        let a = first_repo(&db, a_dir.path(), "alpha", p.id, "client");
        let b = db
            .insert_local_repository(
                b_dir.path().to_str().unwrap(),
                "beta",
                Some(p.id),
                Some("client"),
            )
            .unwrap();
        // A third client of the same project stays out of it — sharing a role
        // is not a link.
        db.insert_local_repository(
            other_dir.path().to_str().unwrap(),
            "gamma",
            Some(p.id),
            Some("client"),
        )
        .unwrap();

        run_project_sync(&db, p.id).unwrap();
        assert!(
            !a_dir.path().join("docs/InOutBox").exists(),
            "a shared role opens no channel on its own"
        );

        db.add_peer_link(a, b.id).unwrap();
        run_project_sync(&db, p.id).unwrap();

        let a_out = a_dir.path().join("docs/InOutBox/outbox/beta");
        let b_in = b_dir.path().join("docs/InOutBox/inbox/alpha");
        assert!(a_out.is_dir(), "channel folders appear for a linked pair");
        assert!(b_dir.path().join("docs/InOutBox/pact/alpha").is_dir());
        assert!(
            !other_dir.path().join("docs/InOutBox").exists(),
            "an unlinked repo of the same role is never pulled in"
        );

        fs::write(a_out.join("NOTE-001_hi.md"), "observation").unwrap();
        run_project_sync(&db, p.id).unwrap();
        assert_eq!(
            fs::read_to_string(b_in.join("NOTE-001_hi.md")).unwrap(),
            "observation"
        );

        fs::write(a_out.join("NOTE-001_hi.done.md"), "closed").unwrap();
        let r = run_project_sync(&db, p.id).unwrap();
        assert!(r.auto_closed.contains(&"NOTE-001_hi.md".to_string()));
        assert!(!b_in.join("NOTE-001_hi.md").exists());
        assert!(!a_out.join("NOTE-001_hi.md").exists());

        // Idempotent: another pass neither resurrects nor errors. Only the
        // channel's own errors matter here — a bare test DB has no bundled
        // templates and no server repo, which the other passes report.
        let r = run_project_sync(&db, p.id).unwrap();
        assert!(
            !r.errors
                .iter()
                .any(|e| matches!(e.code, Code::PeerChannelFailed | Code::VersionConflict)),
            "{:?}",
            r.errors
        );
        assert!(!b_in.join("NOTE-001_hi.md").exists());
    }

    #[test]
    fn test_peer_channel_explicit_link_across_projects() {
        // T-000192: two servers in different products pair only via an explicit
        // link — and the link is what the sync pass walks.
        let db = make_db();
        let a_dir = TempDir::new().unwrap();
        let b_dir = TempDir::new().unwrap();

        let p1 = db.create_project("Lensa", None, "standard").unwrap();
        let p2 = db.create_project("DLemma", None, "standard").unwrap();
        let a = first_repo(&db, a_dir.path(), "lensa-srv", p1.id, "server");
        let b = db
            .insert_local_repository(
                b_dir.path().to_str().unwrap(),
                "dlemma-srv",
                Some(p2.id),
                Some("server"),
            )
            .unwrap();

        run_project_sync(&db, p1.id).unwrap();
        assert!(
            !a_dir.path().join("docs/InOutBox").exists(),
            "no link, no channel"
        );

        db.add_peer_link(a, b.id).unwrap();
        run_project_sync(&db, p1.id).unwrap();
        let a_pact = a_dir.path().join("docs/InOutBox/pact/dlemma-srv");
        let b_pact = b_dir.path().join("docs/InOutBox/pact/lensa-srv");
        assert!(a_pact.is_dir() && b_pact.is_dir());

        // Both sides author into the same pact folder; the union must keep both.
        fs::write(a_pact.join("PACT-001_shared.md"), "proposal").unwrap();
        fs::write(b_pact.join("PACT-001_shared.ack.md"), "agreed").unwrap();
        run_project_sync(&db, p1.id).unwrap();
        for dir in [&a_pact, &b_pact] {
            assert!(dir.join("PACT-001_shared.md").exists());
            assert!(dir.join("PACT-001_shared.ack.md").exists());
        }

        // Unlinking stops future syncing without deleting what was exchanged.
        db.remove_peer_link(a, b.id).unwrap();
        fs::write(a_pact.join("PACT-002_next.md"), "second").unwrap();
        run_project_sync(&db, p1.id).unwrap();
        assert!(
            !b_pact.join("PACT-002_next.md").exists(),
            "an unlinked pair must not sync"
        );
        assert!(
            b_pact.join("PACT-001_shared.md").exists(),
            "unlinking must not delete history"
        );
    }

    /// T-000243 review (second pass): the render's policy guard must outlive
    /// the `.gitignore` WRITE, not just the policy read — binding the guard
    /// inside the `else` branch let it drop before the write, so an old-ON
    /// render could land after an OFF save or overwrite a newer OFF render.
    /// The probe fires from inside `write_repo_skeletons` right after the
    /// write, while the guard is still held: a specs save (or a phase B policy
    /// section) cannot interleave between the read and the write any more.
    #[test]
    fn the_gitignore_render_holds_the_policy_guard_through_the_write() {
        let db = make_db();
        let project = db.create_project("P", None, "standard").unwrap();
        let dir = TempDir::new().unwrap();
        let repo_id = first_repo(&db, dir.path(), "render", project.id, "tool");
        let repo = db.get_repository(repo_id).unwrap();
        db.set_shared_mode(repo_id, true).unwrap();
        db.set_shared_role(repo_id, Some("main")).unwrap();
        // The owner opts out: the render must keep the specs folder ignored.
        db.set_repo_share_specs(repo_id, false).unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
        sync::shared::install_render_write_probe(repo_id, dir.path(), entered_tx, release_rx);
        let tpl = SkeletonTemplates {
            gitignore: "docs/codex/\ndocs/superpowers/\n".to_string(),
            gitattributes: String::new(),
            todo: String::new(),
            bug_reports: String::new(),
        };
        let base = dir.path().to_path_buf();
        let render = std::thread::spawn(move || {
            let mut c = SyncCounters::new();
            let shared = sync::shared::SharedSync::empty();
            // The repo is this install's own (shared mode on): its policy is
            // its database row, so no git binary is needed to resolve it.
            write_repo_skeletons(
                &db,
                project.id,
                &base,
                &repo,
                &tpl,
                &[],
                &shared,
                None,
                &mut c,
            );
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the render probe never fired: the render did not run");
        assert!(
            sync::shared::specs_policy_guard(repo_id)
                .try_lock()
                .is_err(),
            "the guard must still be held AFTER the .gitignore write"
        );
        release_tx.send(1).unwrap();
        render.join().unwrap();
        let text = fs::read_to_string(dir.path().join(".gitignore")).unwrap();
        assert!(
            text.contains("docs/superpowers/"),
            "the OFF render keeps the specs folder ignored:\n{}",
            text
        );
    }

    /// T-000243 review (fourth pass): without a git binary a HELPER's specs
    /// policy cannot be discovered — the render is refused and `.gitignore`
    /// keeps its last written state instead of answering ON from a possibly
    /// stale work-tree copy (the owner's policy needs no git and is covered
    /// by the test above).
    #[test]
    fn the_gitignore_render_refuses_a_helper_policy_without_git() {
        let db = make_db();
        let project = db.create_project("P", None, "standard").unwrap();
        let dir = TempDir::new().unwrap();
        let repo = db
            .upsert_repository("Owner/api", None, None, None, None, None)
            .unwrap();
        let repo_id = db.bump_repo_id(repo.id);
        db.set_repo_local_path(repo_id, Some(dir.path().to_string_lossy().as_ref()))
            .unwrap();
        db.assign_repository(repo_id, Some(project.id), Some("tool"))
            .unwrap();
        db.set_shared_role(repo_id, Some("contributor")).unwrap();
        // The last render kept the specs folder ignored.
        fs::write(
            dir.path().join(".gitignore"),
            "# --- solo-dev-hub:begin ---\ndocs/superpowers/\n# --- solo-dev-hub:end ---\n",
        )
        .unwrap();
        let tpl = SkeletonTemplates {
            gitignore: "docs/codex/\ndocs/superpowers/\n".to_string(),
            gitattributes: String::new(),
            todo: String::new(),
            bug_reports: String::new(),
        };
        let base = dir.path().to_path_buf();
        let repo = db.get_repository(repo_id).unwrap();
        let mut c = SyncCounters::new();
        let shared = sync::shared::SharedSync::empty();
        write_repo_skeletons(
            &db,
            project.id,
            &base,
            &repo,
            &tpl,
            &[],
            &shared,
            None,
            &mut c,
        );
        let text = fs::read_to_string(dir.path().join(".gitignore")).unwrap();
        assert!(
            text.contains("docs/superpowers/"),
            "a refused render must leave .gitignore untouched:\n{}",
            text
        );
    }

    /// T-000245: the shared-recipient dual-write — a live new-layout body
    /// projects onto the legacy path once, an existing projection is never
    /// rewritten, and a closed pair retires its projection instead of
    /// reviving it.
    #[test]
    fn announce_projections_dual_write_then_retire() {
        let dir = TempDir::new().unwrap();
        autocommit_git(dir.path(), &["init", "-q", "-b", "dev"]);
        autocommit_git(dir.path(), &["config", "user.email", "t@e.c"]);
        autocommit_git(dir.path(), &["config", "user.name", "T"]);
        autocommit_git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "init"]);
        let git = crate::git_ops::check_git_available().expect("git available");
        let legacy = dir.path().join("docs/server-announcements/backend");
        let inbox = dir.path().join("docs/InOutBox/inbox/backend");
        fs::create_dir_all(&inbox).unwrap();

        // A new publication — the projection appears byte-identical.
        fs::write(inbox.join("ANNOUNCE-001_a.md"), "v1").unwrap();
        let mut c = SyncCounters::new();
        deliver_announce_projections(&git, dir.path(), &legacy, &inbox, &mut c);
        assert_eq!(
            fs::read(legacy.join("ANNOUNCE-001_a.md")).unwrap(),
            b"v1",
            "live body projects onto the legacy path"
        );

        // Whatever an old agent did to the projection is its business — the
        // pass must not "repair" the file.
        fs::write(legacy.join("ANNOUNCE-001_a.md"), "tampered").unwrap();
        let mut c = SyncCounters::new();
        deliver_announce_projections(&git, dir.path(), &legacy, &inbox, &mut c);
        assert_eq!(
            fs::read(legacy.join("ANNOUNCE-001_a.md")).unwrap(),
            b"tampered"
        );

        // A second announcement commits, gets acknowledged on the new layout
        // (body deleted by cleanup), and its projection must retire — while
        // the live one stays.
        fs::write(inbox.join("ANNOUNCE-002_b.md"), "x").unwrap();
        let mut c = SyncCounters::new();
        deliver_announce_projections(&git, dir.path(), &legacy, &inbox, &mut c);
        autocommit_git(dir.path(), &["add", "-A"]);
        autocommit_git(dir.path(), &["commit", "-q", "-m", "published"]);
        fs::remove_file(inbox.join("ANNOUNCE-002_b.md")).unwrap();
        let mut c = SyncCounters::new();
        deliver_announce_projections(&git, dir.path(), &legacy, &inbox, &mut c);
        assert!(
            !legacy.join("ANNOUNCE-002_b.md").exists(),
            "the projection of a closed pair retires"
        );
        assert!(
            legacy.join("ANNOUNCE-001_a.md").exists(),
            "a live pair keeps its projection"
        );

        // And a leftover projection of that closed pair is now "closed":
        // migration must never spawn fresh copies from it.
        fs::write(legacy.join("ANNOUNCE-002_b.md"), "x").unwrap();
        let closed = closed_announce_names(&git, dir.path(), &legacy, &inbox);
        assert!(closed.contains("ANNOUNCE-002_b.md"), "{:?}", closed);
        assert!(!closed.contains("ANNOUNCE-001_a.md"));
    }

    // ----- T-000190: portfolio-copy dry-run (spec verification 6) ----------

    /// The sync-relevant surface of one repo mirror: `docs/`, `.sdh/` and the
    /// managed root files. `.git` stays out on purpose — with no `.git` the
    /// copies cannot fetch, push or plumb anywhere, so a dry run can never
    /// touch the originals or the remote.
    fn mirror_portfolio_repo(src: &Path, dst: &Path) {
        fn copy_tree(s: &Path, d: &Path) {
            let Ok(entries) = fs::read_dir(s) else { return };
            for e in entries.filter_map(|e| e.ok()) {
                let sp = e.path();
                let dp = d.join(e.file_name());
                if sp.is_dir() {
                    fs::create_dir_all(&dp).unwrap();
                    copy_tree(&sp, &dp);
                } else if sp.is_file() {
                    fs::create_dir_all(dp.parent().unwrap()).unwrap();
                    fs::copy(&sp, &dp).unwrap();
                }
            }
        }
        for sub in ["docs", ".sdh"] {
            copy_tree(&src.join(sub), &dst.join(sub));
        }
        for f in [".gitignore", ".gitattributes", "CLAUDE.md"] {
            if let Ok(bytes) = fs::read(src.join(f)) {
                fs::write(dst.join(f), bytes).unwrap();
            }
        }
    }

    /// rel-path → (len, hash) for every file under `root`. DefaultHasher is
    /// std-only and good enough to compare two snapshots of one tree.
    fn inventory(root: &Path) -> std::collections::BTreeMap<String, (u64, u64)> {
        use std::hash::{Hash, Hasher};
        let mut map = std::collections::BTreeMap::new();
        fn walk(dir: &Path, root: &Path, map: &mut std::collections::BTreeMap<String, (u64, u64)>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for e in entries.filter_map(|e| e.ok()) {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, root, map);
                } else if p.is_file() {
                    let rel = p
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    let bytes = fs::read(&p).unwrap_or_default();
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    bytes.hash(&mut h);
                    map.insert(rel, (bytes.len() as u64, h.finish()));
                }
            }
        }
        walk(root, root, &mut map);
        map
    }

    /// T-000190 spec, verification 6 ("~45-repo reality"): run every project's
    /// sync against a COPY of the live portfolio — a `VACUUM INTO` snapshot of
    /// `data.db` plus `docs/`-only mirrors of each repo — never the originals.
    /// Asserts the migration loses no legacy-channel bytes (every file under a
    /// legacy REQ/announce dir either lands under `docs/InOutBox/` or stays
    /// where it was) and that a second sync is a no-op (identical inventory).
    ///
    /// Run: `cargo test portfolio_dry_run -- --include-ignored --nocapture`
    /// (optionally `SDH_DRYRUN_DB=<path to data.db>`).
    #[ignore = "dry-run on a copy of the live portfolio; opt-in via --include-ignored"]
    #[test]
    fn portfolio_dry_run_migrates_channel_folders() {
        let src_db = std::env::var("SDH_DRYRUN_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                dirs::data_local_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("solo-dev-hub")
                    .join("data.db")
            });
        if !src_db.exists() {
            eprintln!(
                "portfolio dry-run: no live data.db at {:?} — skipped",
                src_db
            );
            return;
        }
        let tmp = TempDir::new().unwrap();
        // A consistent snapshot even while the app runs (WAL-safe).
        let copy_db = tmp.path().join("data.db");
        let conn = rusqlite::Connection::open(&src_db).unwrap();
        conn.execute(
            &format!(
                "VACUUM INTO '{}'",
                copy_db
                    .display()
                    .to_string()
                    .replace('\\', "/")
                    .replace('\'', "''")
            ),
            [],
        )
        .unwrap();
        drop(conn);
        let db = AppDb::new(copy_db).unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        // Mirror every repo's sync surface and repoint the copy's local_path.
        let repos = db.list_repos_with_local_path(None).unwrap();
        let mut mirrored = 0usize;
        for r in &repos {
            let Some(lp) = r.local_path.as_deref() else {
                continue;
            };
            let src = Path::new(lp);
            if !src.is_dir() {
                continue;
            }
            let dst = tmp.path().join(format!("repo-{}", r.id));
            mirror_portfolio_repo(src, &dst);
            db.set_repo_local_path(r.id, dst.to_str()).unwrap();
            mirrored += 1;
        }

        // Legacy-channel bytes present BEFORE the sync, per repo: hash → the
        // rel path that produced it (for error messages).
        const LEGACY: &[&str] = &[
            "docs/backend-requirements",
            "docs/client-requirements",
            "docs/microservice-requirements",
            "docs/server-requirements",
            "docs/server-announcements",
            "docs/microservice-announcements",
        ];
        let mirror_of = |rid: i64| tmp.path().join(format!("repo-{}", rid));
        let mut legacy_before: std::collections::BTreeMap<
            i64,
            std::collections::BTreeMap<u64, String>,
        > = Default::default();
        // Q3: `docs/InOutBox/registry/` ledgers are agent-owned — the app may
        // carry them through git but must never create or rewrite one.
        let mut registry_before: std::collections::BTreeMap<i64, Vec<(String, u64)>> =
            Default::default();
        for r in &repos {
            for (rel, (_, h)) in inventory(&mirror_of(r.id)) {
                if LEGACY.iter().any(|d| rel.starts_with(&format!("{}/", d))) {
                    legacy_before
                        .entry(r.id)
                        .or_default()
                        .entry(h)
                        .or_insert(rel.clone());
                }
                if rel.starts_with("docs/InOutBox/registry/") {
                    registry_before.entry(r.id).or_default().push((rel, h));
                }
            }
        }

        // First pass: the real entry point, every project.
        let mut issues = Vec::new();
        for p in db.list_projects().unwrap() {
            if let Ok(r) = run_project_sync_in(&db, p.id, Some(home.clone())) {
                issues.extend(
                    r.errors
                        .iter()
                        .map(|i| format!("{}: {:?} {}", p.name, i.code, i.subject)),
                );
            }
        }

        // Every legacy byte is accounted for inside the same repo: moved
        // under docs/InOutBox/, or still at its own path (a divergent
        // migration keeps both versions; an unmigrated file stays).
        let mut lost = Vec::new();
        let mut after_invs: std::collections::BTreeMap<i64, _> = Default::default();
        for r in &repos {
            let inv = inventory(&mirror_of(r.id));
            let hashes: std::collections::HashSet<u64> = inv.values().map(|(_, h)| *h).collect();
            for (h, rel) in legacy_before.get(&r.id).into_iter().flatten() {
                if !hashes.contains(h) {
                    lost.push(format!("{}: {}", r.display_name(), rel));
                }
            }
            let registry_after: Vec<(String, u64)> = inv
                .iter()
                .filter(|(rel, _)| rel.starts_with("docs/InOutBox/registry/"))
                .map(|(rel, (_, h))| (rel.clone(), *h))
                .collect();
            assert_eq!(
                registry_before.get(&r.id).cloned().unwrap_or_default(),
                registry_after,
                "the app must never write ledger content ({})",
                r.display_name()
            );
            after_invs.insert(r.id, inv);
        }
        assert!(
            lost.is_empty(),
            "the migration lost channel bytes:\n{}",
            lost.join("\n")
        );

        // Second pass: a no-op — identical inventory on every repo.
        for p in db.list_projects().unwrap() {
            let _ = run_project_sync_in(&db, p.id, Some(home.clone()));
        }
        let mut churn = Vec::new();
        for r in &repos {
            let now = inventory(&mirror_of(r.id));
            let before = after_invs.get(&r.id).unwrap();
            if &now != before {
                let mut detail = String::new();
                for (rel, _) in &now {
                    if !before.contains_key(rel.as_str()) {
                        detail.push_str(&format!("\n  + {}", rel));
                    }
                }
                for (rel, (ph, _)) in before {
                    match now.get(rel.as_str()) {
                        None => detail.push_str(&format!("\n  - {}", rel)),
                        Some((nh, _)) if nh != ph => detail.push_str(&format!("\n  ~ {}", rel)),
                        _ => {}
                    }
                }
                churn.push(format!("{}{}", r.display_name(), detail));
            }
        }
        assert!(
            churn.is_empty(),
            "second sync was not a no-op for:\n{}",
            churn.join("\n")
        );

        eprintln!(
            "portfolio dry-run: {} repos mirrored, {} projects synced, {} legacy-channel files accounted, {} sync issues (see below)\n{}",
            mirrored,
            db.list_projects().unwrap().len(),
            legacy_before.values().map(|m| m.len()).sum::<usize>(),
            issues.len(),
            issues.join("\n")
        );
    }
}
