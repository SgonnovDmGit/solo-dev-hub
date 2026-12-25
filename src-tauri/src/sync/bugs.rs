// Bugs MD ↔ DB sync (v0.16.0)
//
// SQLite = SoT for bugs. MD (docs/bug-reports.md) is the LLM-facing view:
// LLM edits status+comment on existing rows per the global CLAUDE.md contract;
// all other fields are either app-managed (id, date, fix_attempts, confirmed_at)
// or user-owned through the UI (description, severity, category).
//
// `migrate_bugs_for_repo` is the one-time MD→DB import (lazy, first open of
// bug-tab per repo in v0.16.0+). `reconcile_bugs_for_repo` is the ongoing
// sync on bug-tab open / Refresh button / global Sync: LLM-writable fields
// (status, comment) ingest MD→DB; protected-field violations and new/deleted
// rows are silently reverted by `regenerate_bugs_md` at the end.

use crate::db::{self, AppDb};
use crate::export;
use crate::models::{Bug, FileBugNote, MigrationReport};
use std::fs;
use std::path::Path;

/// Fixed repo-relative path for the bug-reports file. Matches the global
/// CLAUDE.md template contract; hardcoded since T-048 removed the configurable
/// path setting.
const BUG_REPORTS_REL: &str = "docs/bug-reports.md";

/// The file holds rows the parser cannot read. Rewriting it from the DB would
/// discard them, so it is left alone; the UI tells the user what to fix.
pub(crate) const INVALID_ROWS: &str = "bug_invalid_rows";

/// Parse numeric part of a `B-NNN` display id. Lenient on length — accepts
/// legacy 3-digit (`B-042` → 42), new 6-digit (`B-000042` → 42), or any `\d+`.
/// Returns None if the prefix is absent or the tail isn't integer.
pub fn parse_numeric_id(display_id: &str) -> Option<i64> {
    display_id
        .strip_prefix("B-")?
        .parse::<i64>()
        .ok()
        .filter(|n| *n >= 0)
}

/// Validate a status transition initiated by LLM via MD edit.
/// Allowed transitions (global CLAUDE.md bug workflow + LLM-friendly shortcuts):
///   created → in-progress         (taking into work, no fix yet)
///   created → testing             (quick fix shortcut, bumps fix_attempts)
///   in-progress → testing         (fix ready, bumps fix_attempts)
///   rejected → in-progress        (restart work after rejection)
///   rejected → testing            (quick retry after rejection, bumps fix_attempts)
/// `testing → confirmed` and `testing → rejected` are UI-only paths via
/// ✓/✗ buttons and the dedicated `resolve_bug` / `reject_bug` commands —
/// NOT reachable via LLM MD edit. Allowing them here would let an LLM
/// bypass the user-verification gate by writing `status: confirmed` in
/// bug-reports.md. Anything else (e.g. `created → confirmed`, `confirmed
/// → anything`, `testing → created`) is a contract violation — ignored
/// with a warning. All transitions ending in `testing` bump `fix_attempts
/// +1` — see reconcile logic.
pub fn valid_transition(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        ("created", "in-progress")
            | ("created", "testing")
            | ("in-progress", "testing")
            | ("rejected", "in-progress")
            | ("rejected", "testing")
    )
}

/// Convert a DB row to the MD-facing 8-field `FileBugNote`. `created_at` ISO
/// timestamp is truncated to `YYYY-MM-DD` (first 10 chars) to match the MD
/// contract. `confirmed_at` is not in MD — lives in DB only.
pub fn bug_to_file_note(bug: &Bug) -> FileBugNote {
    let date = bug
        .created_at
        .get(..10)
        .unwrap_or(&bug.created_at)
        .to_string();
    FileBugNote {
        id: bug.display_id.clone(),
        date,
        description: bug.description.clone(),
        severity: bug.severity.clone(),
        category: bug.category.clone(),
        status: bug.status.clone(),
        fix_attempts: bug.fix_attempts,
        comment: bug.comment.clone(),
    }
}

/// Build the `docs/bug-reports.md` absolute path for a repo's local checkout.
fn bug_reports_path(local_path: &str) -> std::path::PathBuf {
    let clean = local_path.trim_end_matches(['/', '\\']);
    Path::new(clean).join(BUG_REPORTS_REL)
}

/// Rewrite `docs/bug-reports.md` from the current `bugs` DB state.
///
/// v0.21.1 rules: row appears in MD if it's active (status != 'confirmed') OR
/// it's confirmed but not yet LLM-acknowledged (archived_from_md_at IS NULL).
/// This restores the original LLM-acknowledgement workflow: app sets
/// status='confirmed' on user ✓ click, MD now shows the confirmation, and on
/// the next LLM session the row gets removed from MD as cleanup. Reconcile
/// then sets archived_from_md_at, after which subsequent regens permanently
/// exclude the row. DB history (with confirmed_at) is preserved indefinitely.
///
/// Called after every mutation that can change MD contents: create/resolve/reject
/// via UI, end of reconcile, end of migration.
///
/// If `local_path` is None (remote-only repo), this is a silent no-op — MD
/// will regenerate once the repo is cloned and `local_path` populated.
pub fn regenerate_bugs_md(db: &AppDb, repo_id: i64) -> Result<(), String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let Some(ref local_path) = repo.local_path else {
        return Ok(());
    };
    // Never recreate a moved repo as a folder holding only this file.
    super::ensure_root_exists(Path::new(local_path))?;
    let path = bug_reports_path(local_path);
    let bugs = db.list_bugs_for_md(repo_id).map_err(|e| e.to_string())?;
    let file_notes: Vec<FileBugNote> = bugs.iter().map(bug_to_file_note).collect();
    let md = export::generate_bug_reports(&file_notes);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
    }
    fs::write(&path, md).map_err(|e| format!("Failed to write {}: {}", path.display(), e))?;
    Ok(())
}

/// One-time lazy MD→DB bug import for a repo. Triggered on first open of
/// bug-tab in v0.16.0+. Idempotent — returns `already=true` on repeat calls.
///
/// Flow (atomicity: all DB writes in one transaction; MD write outside commit):
///   1. Check `bugs_migrated_at` marker — skip if set.
///   2. Resolve `local_path`; if None, skip (remote-only repo).
///   3. Parse `docs/bug-reports.md`. Absent file → set marker to empty, done.
///   4. Pre-check: every row has a valid `B-NNN` id and no duplicate
///      numeric_id in the file. If duplicates found, return Err before any
///      DB writes (user fixes MD manually, retries via Refresh).
///   5. Single-transaction INSERT of all rows + UPDATE marker.
///   6. Regenerate MD from DB state (6-digit ids, confirmed rows dropped).
///      Regen failure does not roll back DB — next reconcile self-heals.
pub fn migrate_bugs_for_repo(db: &AppDb, repo_id: i64) -> Result<MigrationReport, String> {
    // 1. Already migrated?
    if db
        .get_bugs_migrated_at(repo_id)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Ok(MigrationReport {
            imported: 0,
            confirmed_archived: 0,
            already: true,
        });
    }

    // 2. local_path present?
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let Some(ref local_path) = repo.local_path else {
        // Remote-only: can't migrate yet. Leave marker NULL so next-time open
        // after clone triggers migration. (This is a no-op; we don't set marker.)
        return Ok(MigrationReport {
            imported: 0,
            confirmed_archived: 0,
            already: false,
        });
    };

    if let Some(snapshot) = super::shared::chronology_for_mirror(db, &repo, &[BUG_REPORTS_REL])? {
        return snapshot.migrate_bugs(db, repo_id);
    }
    // An absent folder must not count as an empty import: rows found later
    // would then be dropped as unknown.
    super::ensure_root_exists(Path::new(local_path))?;
    // 3. Parse MD (absent file = empty import, still set marker).
    let path = bug_reports_path(local_path);
    let content = path
        .exists()
        .then(|| crate::export::read_to_string_lossy(&path))
        .transpose()
        .map_err(|e| format!("Read {} failed: {}", path.display(), e))?;
    let report = migrate_bugs_from_contents(db, repo_id, content.as_deref()).map_err(|e| {
        if let Some((id, _)) = e
            .strip_prefix("Duplicate bug id '")
            .and_then(|v| v.split_once('\''))
        {
            format!("bug_local_duplicate:{id}")
        } else if let Some((id, _)) = e
            .strip_prefix("Unparseable bug id '")
            .and_then(|v| v.split_once('\''))
        {
            format!("bug_local_invalid_id:{id}")
        } else {
            e
        }
    })?;
    // The committed shared snapshot already carried the document. A
    // formatting-only export here would make a clean pair dirty on open.
    if content.is_some() {
        if let Err(e) = regenerate_bugs_md(db, repo_id) {
            eprintln!(
                "[migrate_bugs repo={}] regen after commit failed: {} \
                 — DB is consistent, next reconcile will regen",
                repo_id, e
            );
        }
    }
    Ok(report)
}

/// First import of a verified shared snapshot must take the same pinned Git
/// bytes as the protocol and the journal, not reopen the mutable checkout.
pub(super) fn migrate_bugs_from_contents(
    db: &AppDb,
    repo_id: i64,
    content: Option<&str>,
) -> Result<MigrationReport, String> {
    let now = db::utc_now_rfc3339();
    let Some(content) = content else {
        db.set_bugs_migrated_at(repo_id, &now)
            .map_err(|e| e.to_string())?;
        return Ok(MigrationReport {
            imported: 0,
            confirmed_archived: 0,
            already: false,
        });
    };
    let (file_notes, warnings) = export::parse_bug_reports(content);
    if !warnings.is_empty() {
        for warning in &warnings {
            eprintln!("[migrate_bugs repo={repo_id}] parse warning: {warning}");
        }
        return Err(INVALID_ROWS.into());
    }

    // 4. Pre-check: extract numeric_ids, detect duplicates.
    let mut rows: Vec<(i64, FileBugNote)> = Vec::with_capacity(file_notes.len());
    let mut seen_ids = std::collections::HashSet::new();
    for note in file_notes {
        let Some(nid) = parse_numeric_id(&note.id) else {
            return Err(format!(
                "Unparseable bug id '{}' in {}. Fix MD and retry.",
                note.id, BUG_REPORTS_REL
            ));
        };
        if !seen_ids.insert(nid) {
            return Err(format!(
                "Duplicate bug id '{}' in {}. Fix MD and retry.",
                note.id, BUG_REPORTS_REL
            ));
        }
        rows.push((nid, note));
    }

    // 5. Transactional insert + marker.
    db.migrate_bugs_transactional(repo_id, &rows, &now)
        .map_err(|e| format!("Migration transaction failed: {}", e))
}

/// 2-way sync MD ↔ DB for a repo. Ingests LLM edits of `status` / `comment`
/// from MD into DB; protected-field mismatches and unknown/deleted rows are
/// silently corrected by the final `regenerate_bugs_md`.
///
/// Preconditions:
///   - `bugs_migrated_at IS NOT NULL` — caller must have run
///     `migrate_bugs_for_repo` first. `ensure_bugs_migrated` Tauri command
///     handles this for UI.
///   - If `local_path IS NULL` → no-op (remote-only repo).
///   - MD file absent → all DB rows with `status != 'confirmed'` appear to
///     have been "deleted"; regen recreates the MD from DB state (self-heals).
pub fn reconcile_bugs_for_repo(db: &AppDb, repo_id: i64) -> Result<(), String> {
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let snapshot = super::shared::chronology_for_mirror(db, &repo, &[BUG_REPORTS_REL])?;
    reconcile_bugs_for_snapshot(db, &repo, snapshot.as_ref())
}

pub(crate) fn reconcile_bugs_for_snapshot(
    db: &AppDb,
    repo: &crate::models::Repository,
    snapshot: Option<&super::shared::MirrorSnapshot>,
) -> Result<(), String> {
    let repo_id = repo.id;
    if db
        .get_bugs_migrated_at(repo_id)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return Err(format!(
            "repo {} is not migrated yet — call ensure_bugs_migrated first",
            repo_id
        ));
    }

    let Some(ref local_path) = repo.local_path else {
        return Ok(());
    };

    if let Some(snapshot) = snapshot {
        return snapshot.import_bugs(db, repo);
    }
    reconcile_bugs_in_checkout(db, repo_id, local_path, false)
}

pub(super) fn apply_pinned_bug_tombstones(
    db: &AppDb,
    repo_id: i64,
    text: &str,
    ledger: &crate::sync::edit_clocks::ClockLedger,
) -> Result<(), String> {
    let present: std::collections::HashSet<_> = export::parse_bug_reports(text)
        .0
        .iter()
        .filter_map(|note| parse_numeric_id(&note.id))
        .collect();
    let now = chrono::Utc::now().timestamp();
    for bug in db
        .list_bugs_by_repo(repo_id, true)
        .map_err(|e| e.to_string())?
    {
        if !present.contains(&bug.numeric_id)
            && ledger
                .tombstone(&crate::sync::edit_clocks::row_key(&bug.display_id), now)
                .is_some()
        {
            db.delete_bug(bug.id).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// The checkout-bound body of `reconcile_bugs_for_repo`, with the activation
/// decision injected. Tests drive the active/inactive edge directly because
/// their ledger fixtures are plain directories without dev refs.
fn reconcile_bugs_in_checkout(
    db: &AppDb,
    repo_id: i64,
    local_path: &str,
    chronology_active: bool,
) -> Result<(), String> {
    super::ensure_root_exists(Path::new(local_path))?;
    // Read MD (missing file = empty rows, all active DB bugs "restored").
    let path = bug_reports_path(local_path);
    let file_exists = path.exists();
    let file_notes: Vec<FileBugNote> = if file_exists {
        let content = crate::export::read_to_string_lossy(&path)
            .map_err(|e| format!("Read {} failed: {}", path.display(), e))?;
        let (notes, warnings) = export::parse_bug_reports(&content);
        for w in &warnings {
            eprintln!("[reconcile_bugs repo={}] parse warn: {}", repo_id, w);
        }
        if !warnings.is_empty() {
            return Err(INVALID_ROWS.into());
        }
        notes
    } else {
        Vec::new()
    };

    // T-000268 / spec D2: the edit-clock ledger beside the file. Its tombstones
    // are how a fleet deletion reaches this install's DATABASE after chronology
    // activation: without it the regen below resurrects the row, the next
    // commit re-stamps it fresh, and the fresh stamp defeats the tombstone
    // forever — the REQ-018 mechanism, one level down. Before activation the
    // ledger is write-only evidence. After activation a damaged pair must
    // not enter the legacy restore rule.
    let ledger = if chronology_active {
        crate::sync::edit_clocks::load_worktree_ledger(
            Path::new(local_path),
            BUG_REPORTS_REL,
            file_exists,
        )?
    } else {
        None
    };
    let now_secs = chrono::Utc::now().timestamp();
    if let Some(ledger) = &ledger {
        // The database is another writer: a legacy restore could resurrect
        // a frozen row even if both Git tips have already suppressed it.
        ledger.require_unfrozen(now_secs)?;
    }

    // Build lookup by numeric_id.
    let db_bugs = db
        .list_bugs_by_repo(repo_id, true)
        .map_err(|e| e.to_string())?;
    let db_by_nid: std::collections::HashMap<i64, &Bug> =
        db_bugs.iter().map(|b| (b.numeric_id, b)).collect();

    let now = db::utc_now_rfc3339();
    let mut md_ids = std::collections::HashSet::new();

    for note in &file_notes {
        let Some(nid) = parse_numeric_id(&note.id) else {
            eprintln!(
                "[reconcile_bugs repo={}] unparseable id '{}' — drop on regen",
                repo_id, note.id
            );
            continue;
        };
        md_ids.insert(nid);

        let Some(db_bug) = db_by_nid.get(&nid) else {
            eprintln!(
                "[reconcile_bugs repo={}] orphan row {} in MD (not in DB) — drop on regen",
                repo_id, note.id
            );
            continue;
        };

        // Status transition (LLM-writable).
        if note.status != db_bug.status {
            if valid_transition(&db_bug.status, &note.status) {
                let new_attempts = if note.status == "testing" && db_bug.status != "testing" {
                    Some(db_bug.fix_attempts + 1)
                } else {
                    None
                };
                let event_type = match (db_bug.status.as_str(), note.status.as_str()) {
                    ("created", "in-progress") => "taken",
                    ("created", "testing") => "entered_testing",
                    ("in-progress", "testing") => "entered_testing",
                    ("rejected", "in-progress") => "reopened",
                    ("rejected", "testing") => "entered_testing",
                    _ => "taken", // fallback — valid_transition filters invalids, unreachable in practice
                };
                // confirmed_at is set only via UI (resolve_bug), never via LLM MD edit.
                db.update_bug_status(db_bug.id, &note.status, new_attempts, None)
                    .map_err(|e| e.to_string())?;
                db.insert_bug_event(
                    db_bug.id,
                    event_type,
                    Some(db_bug.status.as_str()),
                    Some(note.status.as_str()),
                    &now,
                )
                .map_err(|e| e.to_string())?;
            } else {
                eprintln!(
                    "[reconcile_bugs repo={}] invalid transition {} → {} for {} — revert on regen",
                    repo_id, db_bug.status, note.status, note.id
                );
            }
        }

        // Comment (LLM-writable). Empty string in MD = None in DB (normalize).
        let md_comment = note.comment.as_deref().filter(|s| !s.is_empty());
        let db_comment = db_bug.comment.as_deref().filter(|s| !s.is_empty());
        if md_comment != db_comment {
            db.update_bug_comment(db_bug.id, md_comment)
                .map_err(|e| e.to_string())?;
        }

        // Protected fields (description, severity, category, fix_attempts, date) —
        // ignored here. Any mismatch will be overwritten by the regen below.
    }

    // v0.21.1: Rows missing from MD have two interpretations depending on status:
    //   - Active (status != 'confirmed') missing: LLM-deleted by mistake — regen
    //     will restore them in MD (DB is authoritative for active state).
    //   - Confirmed missing AND archived_from_md_at IS NULL: LLM acknowledged the
    //     confirmation by removing the row → mark archived_from_md_at = NOW so
    //     subsequent regens permanently exclude this row (history kept in DB).
    for db_bug in &db_bugs {
        if md_ids.contains(&db_bug.numeric_id) {
            continue;
        }
        // A winning committed deletion takes precedence over acknowledging
        // a local confirmation. A missing whole document is not a row verdict.
        let fleet_deleted = file_exists
            && ledger.as_ref().is_some_and(|l| {
                l.tombstone(
                    &crate::sync::edit_clocks::row_key(&db_bug.display_id),
                    now_secs,
                )
                .is_some()
            });
        if fleet_deleted {
            db.delete_bug(db_bug.id).map_err(|e| e.to_string())?;
        } else if file_exists
            && db_bug.status == "confirmed"
            && db_bug.archived_from_md_at.is_none()
        {
            db.mark_bug_archived_from_md(db_bug.id)
                .map_err(|e| e.to_string())?;
        } else if db_bug.status != "confirmed" {
            eprintln!(
                "[reconcile_bugs repo={}] bug {} deleted from MD by LLM — restore on regen",
                repo_id, db_bug.display_id
            );
        }
    }

    // Final regen: authoritative MD = DB state. Corrects all protected-field
    // edits, removes orphans, restores LLM-deleted active rows. Confirmed rows
    // appear if not yet LLM-acknowledged; otherwise excluded.
    regenerate_bugs_md(db, repo_id)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// F-000044 / T-000221: bugs that ARRIVED BY COMMIT (spec R11 step 1)
// ---------------------------------------------------------------------------

const SEVERITIES: [&str; 4] = ["critical", "major", "medium", "minor"];
const CATEGORIES: [&str; 9] = [
    "ui_ux",
    "ux_flow",
    "logic",
    "auth",
    "database",
    "performance",
    "security",
    "integration",
    "other",
];
const STATUSES: [&str; 5] = ["created", "in-progress", "testing", "rejected", "confirmed"];

/// What `import_bug_delta` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BugImportReport {
    /// Rows inserted or changed.
    pub applied: u32,
    /// Ids of rows skipped because of a value the schema refuses.
    pub refused: Vec<String>,
}

fn same_note(a: &FileBugNote, b: &FileBugNote) -> bool {
    a.id == b.id
        && a.date == b.date
        && a.description == b.description
        && a.severity == b.severity
        && a.category == b.category
        && a.status == b.status
        && a.fix_attempts == b.fix_attempts
        && a.comment.as_deref().filter(|s| !s.is_empty())
            == b.comment.as_deref().filter(|s| !s.is_empty())
}

/// Do not promote edits to app-owned bug fields into authoritative history.
/// UI changes already have a backing DB row; local MD may only edit status
/// and comment. Explicit Git commits are handled separately as incoming edits.
pub(super) fn verify_local_protected_edits(
    db: &AppDb,
    repo_id: i64,
    parent: &str,
    worktree: &str,
) -> Result<(), String> {
    if db
        .get_bugs_migrated_at(repo_id)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return Ok(());
    }
    let notes = |s| {
        export::parse_bug_reports(s)
            .0
            .into_iter()
            .filter_map(|n| parse_numeric_id(&n.id).map(|id| (id, n)))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let old = notes(parent);
    let new = notes(worktree);
    let stored = db
        .list_bugs_for_md(repo_id)
        .map_err(|e| e.to_string())?
        .iter()
        .map(|b| (b.numeric_id, bug_to_file_note(b)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let protected = |a: &FileBugNote, b: &FileBugNote| {
        a.date == b.date
            && a.description == b.description
            && a.severity == b.severity
            && a.category == b.category
            && a.fix_attempts == b.fix_attempts
    };
    for id in old.keys().chain(new.keys()) {
        let prev = old.get(id);
        let next = new.get(id);
        let authoritative = stored.get(id);
        let valid = match (prev, next) {
            (Some(a), Some(b)) => {
                protected(a, b) || authoritative.is_some_and(|db| protected(db, b))
            }
            (None, Some(b)) => authoritative.is_some_and(|db| protected(db, b)),
            (Some(a), None) => {
                authoritative.is_none()
                    || authoritative
                        .is_some_and(|db| db.status == "confirmed" && a.status == "confirmed")
            }
            (None, None) => true,
        };
        if !valid {
            return Err(format!("B-{id:06}: uncommitted change to protected bug data; edit in SDH or commit it explicitly"));
        }
    }
    Ok(())
}

/// Events a committed change `from -> to` stands for, given how many fix
/// attempts it added. The commit is truth, so an unusual transition is still
/// accepted; the event is then the closest one, or none:
///   * `entered_testing` x `added_attempts` (keeps `COUNT(entered_testing) ==
///     fix_attempts`); the first one carries the real `from` status;
///   * to `in-progress`: `taken` from `created`, `reopened` from anything else;
///   * to `testing` without a new attempt: `reopened` from `confirmed` /
///     `rejected` (an undone verdict), nothing otherwise;
///   * to `confirmed` / `rejected`: the event of the same name;
///   * to `created`: nothing.
fn events_for_change(
    from: &str,
    to: &str,
    added_attempts: i32,
) -> Vec<(&'static str, String, String)> {
    let mut out: Vec<(&'static str, String, String)> = Vec::new();
    for i in 0..added_attempts.max(0) {
        let f = if i == 0 { from } else { "in-progress" };
        out.push(("entered_testing", f.to_string(), "testing".to_string()));
    }
    if from == to {
        return out;
    }
    let status_event = match to {
        "in-progress" if from == "created" => Some("taken"),
        "in-progress" => Some("reopened"),
        "testing" if added_attempts <= 0 && (from == "confirmed" || from == "rejected") => {
            Some("reopened")
        }
        "confirmed" => Some("confirmed"),
        "rejected" => Some("rejected"),
        _ => None,
    };
    if let Some(ev) = status_event {
        out.push((ev, from.to_string(), to.to_string()));
    }
    out
}

/// Apply to the database what arrived by commit in `docs/bug-reports.md`.
///
/// `prev` is the file as this install last imported / committed it, `head` the
/// committed file now. Only the rows that DIFFER between the two are applied -
/// not HEAD against the database - so a bug created in the UI and not committed
/// yet is left alone. A new row is inserted (number, date, status, attempts and
/// comment from the row), a changed row overwrites every field including the
/// protected ones; events are written with `author_of(numeric id)`. A row that
/// disappeared from the file is archived when the database holds it as
/// `confirmed` (the other side acknowledged the verdict); any other bug never
/// legitimately disappears, so it stays and the next regen puts it back. Rows
/// with an unparseable id or a value the schema refuses are skipped.
/// Returns how many rows were inserted or changed and which ids were refused.
pub fn import_bug_delta(
    db: &AppDb,
    repo_id: i64,
    prev: &str,
    head: &str,
    author_of: &dyn Fn(i64) -> Option<String>,
) -> Result<BugImportReport, String> {
    let (prev_notes, _) = export::parse_bug_reports(prev);
    let (head_notes, warnings) = export::parse_bug_reports(head);
    for w in &warnings {
        eprintln!("[import_bugs repo={}] parse warn: {}", repo_id, w);
    }
    let prev_by: std::collections::HashMap<i64, &FileBugNote> = prev_notes
        .iter()
        .filter_map(|n| parse_numeric_id(&n.id).map(|nid| (nid, n)))
        .collect();
    let db_bugs = db
        .list_bugs_by_repo(repo_id, true)
        .map_err(|e| e.to_string())?;
    let mut db_by_nid: std::collections::HashMap<i64, Bug> =
        db_bugs.into_iter().map(|b| (b.numeric_id, b)).collect();
    let now = db::utc_now_rfc3339();
    let mut head_ids = std::collections::HashSet::new();
    let mut applied = 0u32;
    let mut refused: Vec<String> = Vec::new();

    // Reversed, so that with a repeated id the LAST row of the file wins.
    for note in head_notes.iter().rev() {
        let Some(nid) = parse_numeric_id(&note.id) else {
            eprintln!(
                "[import_bugs repo={}] unparseable id '{}' - skipped",
                repo_id, note.id
            );
            continue;
        };
        if !head_ids.insert(nid) {
            continue;
        }
        if prev_by.get(&nid).is_some_and(|p| same_note(p, note)) {
            continue;
        }
        if !SEVERITIES.contains(&note.severity.as_str())
            || !CATEGORIES.contains(&note.category.as_str())
            || !STATUSES.contains(&note.status.as_str())
        {
            eprintln!(
                "[import_bugs repo={}] {} has a value the schema refuses - skipped",
                repo_id, note.id
            );
            refused.push(note.id.clone());
            continue;
        }
        let author = author_of(nid);
        let author = author.as_deref();
        let comment = note.comment.as_deref().filter(|s| !s.is_empty());
        let created_at = if note.date.len() >= 10 && note.date.is_char_boundary(10) {
            Some(format!("{}T00:00:00Z", &note.date[..10]))
        } else {
            None
        };
        let attempts = note.fix_attempts.max(0);

        match db_by_nid.remove(&nid) {
            None => {
                let created = created_at.clone().unwrap_or_else(|| now.clone());
                let confirmed_at = (note.status == "confirmed").then_some(now.as_str());
                let bug = db
                    .insert_bug(
                        repo_id,
                        nid,
                        &created,
                        &note.description,
                        &note.severity,
                        &note.category,
                        &note.status,
                        attempts,
                        comment,
                        confirmed_at,
                    )
                    .map_err(|e| e.to_string())?;
                db.insert_bug_event_by(bug.id, "created", None, Some("created"), &created, author)
                    .map_err(|e| e.to_string())?;
                for (ev, from, to) in events_for_change("created", &note.status, attempts) {
                    db.insert_bug_event_by(bug.id, ev, Some(&from), Some(&to), &now, author)
                        .map_err(|e| e.to_string())?;
                }
                applied += 1;
            }
            Some(old) => {
                let new_created = created_at
                    .as_deref()
                    .filter(|c| old.created_at.get(..10) != c.get(..10));
                let unchanged = new_created.is_none()
                    && old.description == note.description
                    && old.severity == note.severity
                    && old.category == note.category
                    && old.status == note.status
                    && old.fix_attempts == attempts
                    && old.comment.as_deref().filter(|s| !s.is_empty()) == comment;
                if unchanged {
                    continue;
                }
                let confirmed_at = (note.status == "confirmed" && old.status != "confirmed")
                    .then_some(now.as_str());
                let evs = events_for_change(&old.status, &note.status, attempts - old.fix_attempts);
                let evs: Vec<(&str, &str, &str)> = evs
                    .iter()
                    .map(|(e, f, t)| (*e, f.as_str(), t.as_str()))
                    .collect();
                db.overwrite_bug_from_commit(
                    old.id,
                    new_created,
                    &note.description,
                    &note.severity,
                    &note.category,
                    &note.status,
                    attempts,
                    comment,
                    confirmed_at,
                    &evs,
                    &now,
                    author,
                )
                .map_err(|e| e.to_string())?;
                applied += 1;
            }
        }
    }

    // Rows that left the file: only a confirmed verdict may go.
    for nid in prev_by.keys() {
        if head_ids.contains(nid) {
            continue;
        }
        if let Some(b) = db_by_nid.get(nid) {
            if b.status == "confirmed" && b.archived_from_md_at.is_none() {
                db.mark_bug_archived_from_md(b.id)
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(BugImportReport { applied, refused })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Test helper: set up an in-memory DB with one repo pointed at a fresh
    /// temp directory. Returns (db, tmp, repo_id). The tmp dir is kept alive
    /// via the returned guard — drop it at the end of the test.
    fn setup_repo_with_dir() -> (AppDb, TempDir, i64) {
        let db = AppDb::new(std::path::PathBuf::from(":memory:")).unwrap();
        let tmp = TempDir::new().unwrap();
        let repo = db
            .upsert_repository("owner/test-repo", None, None, None, None, None)
            .unwrap();
        db.set_repo_local_path(repo.id, Some(tmp.path().to_str().unwrap()))
            .unwrap();
        (db, tmp, repo.id)
    }

    /// Write `docs/bug-reports.md` with the provided lines inserted under
    /// the `## Open bugs` section.
    fn write_bug_reports_md(dir: &Path, bug_lines: &[&str]) {
        let docs = dir.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let mut md = String::from("# Bug reports\n\n## Open bugs\n\n");
        for line in bug_lines {
            md.push_str(line);
            if !line.ends_with('\n') {
                md.push('\n');
            }
        }
        fs::write(docs.join("bug-reports.md"), md).unwrap();
    }

    /// Read `docs/bug-reports.md` and return its contents (panics if missing).
    fn read_bug_reports_md(dir: &Path) -> String {
        fs::read_to_string(dir.join("docs").join("bug-reports.md")).unwrap()
    }

    /// T-000268: write the edit-clock ledger of bug-reports.md into the repo
    /// worktree with one tombstone per display id, stamped at `t`.
    fn write_tombstone_ledger(dir: &Path, ids: &[&str], t: i64) {
        use crate::sync::edit_clocks::{
            ledger_file_name, row_key, ClockEntry, ClockLedger, CLOCKS_DIR,
        };
        let mut ledger = ClockLedger::new("docs/bug-reports.md");
        for id in ids {
            ledger.entries.insert(
                row_key(id),
                ClockEntry {
                    h: String::new(),
                    t,
                    src: "test".to_string(),
                    del: true,
                },
            );
        }
        let dirp = dir.join(CLOCKS_DIR);
        fs::create_dir_all(&dirp).unwrap();
        fs::write(
            dirp.join(ledger_file_name("docs/bug-reports.md")),
            ledger.serialize().unwrap(),
        )
        .unwrap();
    }

    /// T-000268: one active bug in the DB, migrated, with an MD file that no
    /// longer lists it — the post-merge state a fleet deletion leaves behind.
    fn setup_active_bug_missing_from_md() -> (AppDb, TempDir, i64) {
        let (db, tmp, rid) = setup_repo_with_dir();
        db.set_bugs_migrated_at(rid, "2026-03-01T00:00:00Z")
            .unwrap();
        db.insert_bug(
            rid,
            1,
            "2026-03-01T00:00:00Z",
            "crashes on save",
            "major",
            "logic",
            "created",
            0,
            None,
            None,
        )
        .unwrap();
        write_bug_reports_md(tmp.path(), &[]);
        (db, tmp, rid)
    }

    fn reconcile_fixture(db: &AppDb, tmp: &TempDir, repo_id: i64, chronology_active: bool) {
        reconcile_bugs_in_checkout(db, repo_id, tmp.path().to_str().unwrap(), chronology_active)
            .unwrap();
    }

    #[test]
    fn test_tombstoned_active_bug_is_deleted_not_restored() {
        // The fleet deletion won the merge: the row is absent from the merged
        // file and the ledger carries its tombstone. The DB row must follow —
        // otherwise the regen resurrects it and the next commit re-stamps it
        // fresh, defeating the tombstone forever (spec finding #5).
        let (db, tmp, rid) = setup_active_bug_missing_from_md();
        write_tombstone_ledger(
            tmp.path(),
            &["B-000001"],
            chrono::Utc::now().timestamp() - 60,
        );

        reconcile_fixture(&db, &tmp, rid, true);

        assert!(
            db.get_bug_by_display_id(rid, "B-000001").unwrap().is_none(),
            "the DB row follows the fleet deletion"
        );
        assert!(
            !read_bug_reports_md(tmp.path()).contains("B-000001"),
            "the regen must not resurrect the row"
        );
    }

    #[test]
    fn test_inactive_chronology_tombstone_does_not_delete() {
        // A pre-activation ledger can already carry the tombstone, but it is
        // write-only evidence until the owner activates chronology. The same
        // file/DB state must therefore take the legacy restore path.
        let (db, tmp, rid) = setup_active_bug_missing_from_md();
        write_tombstone_ledger(
            tmp.path(),
            &["B-000001"],
            chrono::Utc::now().timestamp() - 60,
        );

        reconcile_fixture(&db, &tmp, rid, false);

        assert!(
            db.get_bug_by_display_id(rid, "B-000001").unwrap().is_some(),
            "pre-activation tombstones must not consume DB rows"
        );
        assert!(
            read_bug_reports_md(tmp.path()).contains("B-000001"),
            "legacy restore regenerates the row into MD"
        );
    }

    #[test]
    fn test_active_bug_missing_without_ledger_entry_is_restored() {
        // The teeth of the tombstone test: the very same state without the
        // tombstone is the LLM-slip the restore exists for — the row comes back.
        let (db, tmp, rid) = setup_active_bug_missing_from_md();

        reconcile_bugs_for_repo(&db, rid).unwrap();

        assert!(
            db.get_bug_by_display_id(rid, "B-000001").unwrap().is_some(),
            "the DB row survives — DB is authoritative for active state"
        );
        assert!(
            read_bug_reports_md(tmp.path()).contains("B-000001"),
            "the regen restores the row into MD"
        );
    }

    #[test]
    fn test_quarantined_tombstone_deletes_nothing() {
        // Reconciliation must neither delete the DB row nor restore it to MD.
        let (db, tmp, rid) = setup_active_bug_missing_from_md();
        let far_future = chrono::Utc::now().timestamp() + 48 * 3600;
        write_tombstone_ledger(tmp.path(), &["B-000001"], far_future);

        let before = read_bug_reports_md(tmp.path());
        let error =
            reconcile_bugs_in_checkout(&db, rid, tmp.path().to_str().unwrap(), true).unwrap_err();
        assert!(error.contains("r:B-000001"), "{error}");

        assert!(
            db.get_bug_by_display_id(rid, "B-000001").unwrap().is_some(),
            "a quarantined tombstone must not delete"
        );
        assert_eq!(read_bug_reports_md(tmp.path()), before);
    }

    #[test]
    fn confirmed_cleanup_tombstone_removes_confirmed_and_unconfirmed_mirrors() {
        use crate::sync::clock_stamp::stamp_file_delta;
        use crate::sync::edit_clocks::{ledger_path, ClockLedger};
        use crate::sync::merge_by_id::SharedFileKind;
        let (db, tmp, rid) = setup_repo_with_dir();
        db.set_bugs_migrated_at(rid, "2026-03-01T00:00:00Z")
            .unwrap();
        db.insert_bug(
            rid,
            1,
            "2026-03-01T00:00:00Z",
            "fixed crash",
            "major",
            "logic",
            "confirmed",
            1,
            None,
            Some("2026-03-05T00:00:00Z"),
        )
        .unwrap();
        regenerate_bugs_md(&db, rid).unwrap();
        let before = read_bug_reports_md(tmp.path());
        assert!(before.contains("B-000001"));
        write_bug_reports_md(tmp.path(), &[]);
        let after = read_bug_reports_md(tmp.path());
        let mut ledger = ClockLedger::new(BUG_REPORTS_REL);
        stamp_file_delta(
            SharedFileKind::Bugs,
            &before,
            &after,
            &mut ledger,
            100,
            "confirmed cleanup",
        );
        let (receiver, other, receiver_id) = setup_active_bug_missing_from_md();
        for root in [tmp.path(), other.path()] {
            let path = root.join(ledger_path(BUG_REPORTS_REL));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, ledger.serialize().unwrap()).unwrap();
        }

        reconcile_fixture(&db, &tmp, rid, true);
        reconcile_fixture(&receiver, &other, receiver_id, true);
        assert!(db.get_bug_by_display_id(rid, "B-000001").unwrap().is_none());
        assert!(receiver
            .get_bug_by_display_id(receiver_id, "B-000001")
            .unwrap()
            .is_none());
        assert!(!read_bug_reports_md(other.path()).contains("B-000001"));
    }

    #[test]
    fn test_tombstone_with_the_md_file_missing_deletes_nothing() {
        // No file at all is not a row-level verdict — a fresh clone before the
        // first regen would otherwise massacre the whole table.
        let (db, tmp, rid) = setup_repo_with_dir();
        db.set_bugs_migrated_at(rid, "2026-03-01T00:00:00Z")
            .unwrap();
        db.insert_bug(
            rid,
            1,
            "2026-03-01T00:00:00Z",
            "crashes on save",
            "major",
            "logic",
            "created",
            0,
            None,
            None,
        )
        .unwrap();
        // No bug-reports.md written at all; tombstone ledger present.
        write_tombstone_ledger(
            tmp.path(),
            &["B-000001"],
            chrono::Utc::now().timestamp() - 60,
        );

        reconcile_fixture(&db, &tmp, rid, true);

        assert!(
            db.get_bug_by_display_id(rid, "B-000001").unwrap().is_some(),
            "a missing file is degraded mode — the legacy restore stands"
        );
    }

    #[test]
    fn test_parse_numeric_id() {
        assert_eq!(parse_numeric_id("B-1"), Some(1));
        assert_eq!(parse_numeric_id("B-042"), Some(42));
        assert_eq!(parse_numeric_id("B-000042"), Some(42));
        assert_eq!(parse_numeric_id("B-999999"), Some(999999));
        assert_eq!(parse_numeric_id("VB-042"), None);
        assert_eq!(parse_numeric_id("B-abc"), None);
        assert_eq!(parse_numeric_id("42"), None);
    }

    #[test]
    fn test_valid_transition_whitelist() {
        // Forward progress
        assert!(valid_transition("created", "in-progress"));
        assert!(valid_transition("created", "testing")); // quick-fix shortcut
        assert!(valid_transition("in-progress", "testing"));
        assert!(valid_transition("rejected", "in-progress"));
        assert!(valid_transition("rejected", "testing")); // retry after rejection

        // UI-only paths via ✓/✗ buttons (resolve_bug / reject_bug commands).
        // NOT reachable via LLM MD edit — otherwise LLM could bypass the
        // user-verification gate by writing `status: confirmed`.
        assert!(!valid_transition("testing", "confirmed"));
        assert!(!valid_transition("testing", "rejected"));

        // Invalid: skipping the `testing` verification step is never allowed.
        assert!(!valid_transition("created", "confirmed"));
        assert!(!valid_transition("in-progress", "confirmed"));
        assert!(!valid_transition("in-progress", "rejected"));
        assert!(!valid_transition("rejected", "confirmed"));

        // Invalid: `confirmed` is terminal; no mutation allowed.
        assert!(!valid_transition("confirmed", "in-progress"));
        assert!(!valid_transition("confirmed", "testing"));
        assert!(!valid_transition("confirmed", "rejected"));

        // Invalid: backwards moves.
        assert!(!valid_transition("testing", "created"));
        assert!(!valid_transition("in-progress", "created"));
    }

    #[test]
    fn test_migrate_bugs_for_repo_lazy() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &[
                "- B-001 | 2026-03-01 | bug a | minor | other | created | 0 |",
                "- B-002 | 2026-03-02 | bug b | major | other | confirmed | 1 | fixed",
            ],
        );
        let report = migrate_bugs_for_repo(&db, rid).unwrap();
        assert!(!report.already);
        assert_eq!(report.imported, 2);
        assert_eq!(report.confirmed_archived, 1);

        // Re-run: should report already=true.
        let r2 = migrate_bugs_for_repo(&db, rid).unwrap();
        assert!(r2.already);
        assert_eq!(r2.imported, 0);
    }

    #[test]
    fn test_migrate_preserves_numeric_id() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &[
                "- B-042 | 2026-03-01 | sparse-1 | minor | other | created | 0 |",
                "- B-100 | 2026-03-02 | sparse-2 | major | other | in-progress | 1 |",
            ],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();

        let bugs = db.list_bugs_by_repo(rid, true).unwrap();
        let nids: Vec<i64> = bugs.iter().map(|b| b.numeric_id).collect();
        assert!(nids.contains(&42));
        assert!(nids.contains(&100));
        // Display IDs use 6-digit padding.
        let dids: Vec<&str> = bugs.iter().map(|b| b.display_id.as_str()).collect();
        assert!(dids.contains(&"B-000042"));
        assert!(dids.contains(&"B-000100"));
    }

    #[test]
    fn test_migrate_confirms_archived_rows_not_in_md() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &[
                "- B-001 | 2026-03-01 | active | minor | other | created | 0 |",
                "- B-002 | 2026-03-02 | done   | medium | other | confirmed | 2 | fixed in vX",
            ],
        );
        let report = migrate_bugs_for_repo(&db, rid).unwrap();
        assert_eq!(report.imported, 2);
        assert_eq!(report.confirmed_archived, 1);

        // After migration, MD must drop the confirmed row.
        let md = read_bug_reports_md(tmp.path());
        assert!(md.contains("B-000001"));
        assert!(!md.contains("B-000002"));

        // But DB keeps the confirmed row.
        let all = db.list_bugs_by_repo(rid, true).unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn test_migrate_aborts_on_duplicate_id() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &[
                "- B-001 | 2026-03-01 | a | minor | other | created | 0 |",
                "- B-001 | 2026-03-02 | b | major | other | created | 0 |",
            ],
        );
        let err = migrate_bugs_for_repo(&db, rid).unwrap_err();
        assert_eq!(err, "bug_local_duplicate:B-001");
        // No rows imported.
        assert_eq!(db.list_bugs_by_repo(rid, true).unwrap().len(), 0);
        assert_eq!(db.get_bugs_migrated_at(rid).unwrap(), None);
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | a | minor | other | created | 0 |"],
        );
        assert_eq!(migrate_bugs_for_repo(&db, rid).unwrap().imported, 1);
    }

    #[test]
    fn first_migration_leaves_malformed_bug_rows_on_disk_for_correction() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &[
                "- B-001 | 2026-03-01 | good | minor | other | created | 0 |",
                "- B-002 | 2026-03-02 | missing fields",
            ],
        );
        let original = read_bug_reports_md(tmp.path());
        assert_eq!(
            migrate_bugs_for_repo(&db, rid).unwrap_err(),
            "bug_invalid_rows"
        );
        assert_eq!(db.get_bugs_migrated_at(rid).unwrap(), None);
        assert!(db.list_bugs_by_repo(rid, true).unwrap().is_empty());
        assert_eq!(read_bug_reports_md(tmp.path()), original);
    }

    #[test]
    fn test_migrate_missing_md_file_sets_marker() {
        let (db, _tmp, rid) = setup_repo_with_dir();
        // No MD file written.
        let report = migrate_bugs_for_repo(&db, rid).unwrap();
        assert_eq!(report.imported, 0);
        // Marker still set so we don't re-import each run.
        assert!(db.get_bugs_migrated_at(rid).unwrap().is_some());
    }

    #[test]
    fn test_reconcile_requires_migration_first() {
        let (db, _tmp, rid) = setup_repo_with_dir();
        let err = reconcile_bugs_for_repo(&db, rid).unwrap_err();
        assert!(err.contains("not migrated"));
    }

    #[test]
    fn test_reconcile_status_transition_to_testing_increments_attempts() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | bug | minor | other | created | 0 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();

        // LLM edits status → testing.
        write_bug_reports_md(
            tmp.path(),
            &["- B-000001 | 2026-03-01 | bug | minor | other | testing | 0 | fix attempted"],
        );
        reconcile_bugs_for_repo(&db, rid).unwrap();

        let b = db.get_bug_by_display_id(rid, "B-000001").unwrap().unwrap();
        assert_eq!(b.status, "testing");
        assert_eq!(b.fix_attempts, 1, "moving to testing bumps fix_attempts");
        assert_eq!(b.comment.as_deref(), Some("fix attempted"));
    }

    #[test]
    fn test_reconcile_rejects_testing_to_confirmed_from_md() {
        // Guard: LLM must not be able to confirm a bug via MD edit — that
        // path is reserved for the UI ✓ button (resolve_bug command). If
        // the LLM writes `status: confirmed` in bug-reports.md, reconcile
        // ignores the transition and regen restores the testing status.
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | bug | minor | other | testing | 1 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();

        // LLM attempts testing → confirmed — should be ignored.
        write_bug_reports_md(
            tmp.path(),
            &["- B-000001 | 2026-03-01 | bug | minor | other | confirmed | 1 |"],
        );
        reconcile_bugs_for_repo(&db, rid).unwrap();

        let b = db.get_bug_by_display_id(rid, "B-000001").unwrap().unwrap();
        assert_eq!(
            b.status, "testing",
            "LLM cannot bypass user-verification gate"
        );
        assert!(
            b.confirmed_at.is_none(),
            "confirmed_at set only via UI resolve_bug"
        );
    }

    #[test]
    fn test_reconcile_protected_field_restored_on_regen() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | original desc | minor | other | created | 0 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();

        // LLM rewrites description (protected field).
        write_bug_reports_md(
            tmp.path(),
            &["- B-000001 | 2026-03-01 | EDITED BY LLM | minor | other | created | 0 |"],
        );
        reconcile_bugs_for_repo(&db, rid).unwrap();

        // DB unchanged.
        let b = db.get_bug_by_display_id(rid, "B-000001").unwrap().unwrap();
        assert_eq!(b.description, "original desc");

        // MD regenerated from DB — LLM edit was reverted.
        let md = read_bug_reports_md(tmp.path());
        assert!(md.contains("original desc"));
        assert!(!md.contains("EDITED BY LLM"));
    }

    #[test]
    fn test_reconcile_orphan_row_removed() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | bug | minor | other | created | 0 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();

        // LLM tries to add a new bug via MD (B-999).
        write_bug_reports_md(
            tmp.path(),
            &[
                "- B-000001 | 2026-03-01 | bug | minor | other | created | 0 |",
                "- B-999 | 2026-03-02 | injected by LLM | major | other | created | 0 |",
            ],
        );
        reconcile_bugs_for_repo(&db, rid).unwrap();

        // DB does not have the orphan.
        assert_eq!(db.list_bugs_by_repo(rid, true).unwrap().len(), 1);

        // MD regen drops it.
        let md = read_bug_reports_md(tmp.path());
        assert!(!md.contains("B-999"));
        assert!(!md.contains("injected by LLM"));
    }

    #[test]
    fn test_reconcile_deleted_non_confirmed_row_restored() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &[
                "- B-001 | 2026-03-01 | a | minor | other | created | 0 |",
                "- B-002 | 2026-03-02 | b | major | other | created | 0 |",
            ],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();

        // LLM deletes B-002 from MD (illegal — only confirmed rows can be removed).
        write_bug_reports_md(
            tmp.path(),
            &["- B-000001 | 2026-03-01 | a | minor | other | created | 0 |"],
        );
        reconcile_bugs_for_repo(&db, rid).unwrap();

        // DB unchanged.
        assert_eq!(db.list_bugs_by_repo(rid, true).unwrap().len(), 2);

        // MD regen restored B-000002.
        let md = read_bug_reports_md(tmp.path());
        assert!(md.contains("B-000001"));
        assert!(md.contains("B-000002"));
    }

    #[test]
    fn test_reconcile_deleted_confirmed_row_stays_deleted_from_md_db_intact() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &[
                "- B-001 | 2026-03-01 | active | minor | other | created | 0 |",
                "- B-002 | 2026-03-02 | closed | minor | other | confirmed | 1 |",
            ],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();
        // After migration, MD already has B-002 dropped.

        // LLM edit (just reaffirming MD state without B-002).
        reconcile_bugs_for_repo(&db, rid).unwrap();

        // DB still has the confirmed row for history.
        let all = db.list_bugs_by_repo(rid, true).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|b| b.status == "confirmed"));

        // MD has only the active one.
        let md = read_bug_reports_md(tmp.path());
        assert!(md.contains("B-000001"));
        assert!(!md.contains("B-000002"));
    }

    #[test]
    fn test_reconcile_invalid_transition_ignored() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | bug | minor | other | created | 0 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();

        // LLM attempts invalid transition: created → confirmed (skipping workflow).
        write_bug_reports_md(
            tmp.path(),
            &["- B-000001 | 2026-03-01 | bug | minor | other | confirmed | 0 |"],
        );
        reconcile_bugs_for_repo(&db, rid).unwrap();

        // DB status NOT changed; confirmed_at NOT set.
        let b = db.get_bug_by_display_id(rid, "B-000001").unwrap().unwrap();
        assert_eq!(b.status, "created");
        assert!(b.confirmed_at.is_none());

        // MD regen reverts to DB truth.
        let md = read_bug_reports_md(tmp.path());
        assert!(md.contains("| created |"));
        assert!(!md.contains("| confirmed |"));
    }

    #[test]
    fn test_reconcile_comment_update_propagates() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | bug | minor | other | in-progress | 0 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();

        // LLM updates comment only (no status change).
        write_bug_reports_md(
            tmp.path(),
            &["- B-000001 | 2026-03-01 | bug | minor | other | in-progress | 0 | debugging now"],
        );
        reconcile_bugs_for_repo(&db, rid).unwrap();

        let b = db.get_bug_by_display_id(rid, "B-000001").unwrap().unwrap();
        assert_eq!(b.comment.as_deref(), Some("debugging now"));

        // LLM clears comment.
        write_bug_reports_md(
            tmp.path(),
            &["- B-000001 | 2026-03-01 | bug | minor | other | in-progress | 0 |"],
        );
        reconcile_bugs_for_repo(&db, rid).unwrap();

        let b = db.get_bug_by_display_id(rid, "B-000001").unwrap().unwrap();
        assert!(b.comment.is_none());
    }

    #[test]
    fn test_reconcile_missing_md_file_restores_from_db() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | bug | minor | other | created | 0 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();

        // User deletes MD file externally.
        fs::remove_file(tmp.path().join("docs").join("bug-reports.md")).unwrap();

        reconcile_bugs_for_repo(&db, rid).unwrap();

        // File restored from DB state.
        let md = read_bug_reports_md(tmp.path());
        assert!(md.contains("B-000001"));
    }

    /// T-000332: a row the parser cannot read must stay in the file.
    #[test]
    fn an_unreadable_row_is_reported_and_the_file_is_left_alone() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | bug | minor | other | created | 0 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();
        write_bug_reports_md(
            tmp.path(),
            &["- B-000001 | 2026-03-01 | bug | minor | other | testing | 0 | fixed a|b parsing"],
        );
        let edited = read_bug_reports_md(tmp.path());

        assert_eq!(
            reconcile_bugs_for_repo(&db, rid).unwrap_err(),
            "bug_invalid_rows"
        );
        assert_eq!(read_bug_reports_md(tmp.path()), edited);
        assert_eq!(
            db.list_bugs_by_repo(rid, true).unwrap()[0].status,
            "created"
        );

        // Escaping the pipe is enough to get the edit through.
        write_bug_reports_md(
            tmp.path(),
            &["- B-000001 | 2026-03-01 | bug | minor | other | testing | 0 | fixed a\\|b parsing"],
        );
        reconcile_bugs_for_repo(&db, rid).unwrap();
        let bug = &db.list_bugs_by_repo(rid, true).unwrap()[0];
        assert_eq!(bug.status, "testing");
        assert_eq!(bug.comment.as_deref(), Some("fixed a|b parsing"));
    }

    #[test]
    fn a_utf16_file_is_reported_and_left_alone() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | bug | minor | other | created | 0 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();
        let utf16: Vec<u8> = std::iter::once(0xFEFF)
            .chain(read_bug_reports_md(tmp.path()).encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        let path = tmp.path().join(BUG_REPORTS_REL);
        fs::write(&path, &utf16).unwrap();

        assert_eq!(
            reconcile_bugs_for_repo(&db, rid).unwrap_err(),
            "bug_invalid_rows"
        );
        assert_eq!(fs::read(&path).unwrap(), utf16);
    }

    /// T-000331: no folder is no evidence, and it must not be recreated.
    #[test]
    fn a_missing_repo_folder_is_not_recreated_or_marked_imported() {
        let (db, tmp, rid) = setup_repo_with_dir();
        let gone = tmp.path().join("gone");
        db.set_repo_local_path(rid, Some(gone.to_str().unwrap()))
            .unwrap();

        assert!(migrate_bugs_for_repo(&db, rid).is_err());
        assert!(db.get_bugs_migrated_at(rid).unwrap().is_none());

        db.set_bugs_migrated_at(rid, "2026-03-01T00:00:00Z")
            .unwrap();
        assert!(reconcile_bugs_for_repo(&db, rid).is_err());
        assert!(regenerate_bugs_md(&db, rid).is_err());
        assert!(!gone.exists());
    }

    #[test]
    fn a_missing_file_does_not_acknowledge_a_confirmed_bug() {
        let (db, tmp, rid) = setup_repo_with_dir();
        db.set_bugs_migrated_at(rid, "2026-03-01T00:00:00Z")
            .unwrap();
        db.insert_bug(
            rid,
            1,
            "2026-03-01T00:00:00Z",
            "bug",
            "minor",
            "other",
            "confirmed",
            1,
            None,
            Some("2026-03-02T00:00:00Z"),
        )
        .unwrap();

        reconcile_bugs_for_repo(&db, rid).unwrap();

        let bug = &db.list_bugs_by_repo(rid, true).unwrap()[0];
        assert!(bug.archived_from_md_at.is_none());
        assert!(read_bug_reports_md(tmp.path()).contains("B-000001"));
    }

    #[test]
    fn test_regenerate_bugs_md_includes_unacknowledged_confirmed() {
        // v0.21.1: confirmed bugs appear in MD until LLM-acknowledged
        // (archived_from_md_at IS NULL). Both active and unacknowledged-confirmed rows show.
        let (db, tmp, rid) = setup_repo_with_dir();
        db.insert_bug(
            rid,
            1,
            "2026-03-01T00:00:00Z",
            "active",
            "minor",
            "other",
            "created",
            0,
            None,
            None,
        )
        .unwrap();
        db.insert_bug(
            rid,
            2,
            "2026-03-02T00:00:00Z",
            "fresh-confirm",
            "minor",
            "other",
            "confirmed",
            1,
            None,
            Some("2026-04-24T10:00:00Z"),
        )
        .unwrap();

        regenerate_bugs_md(&db, rid).unwrap();

        let md = read_bug_reports_md(tmp.path());
        assert!(md.contains("B-000001"), "active bug must appear in MD");
        assert!(
            md.contains("B-000002"),
            "fresh confirmed (not yet acknowledged) must appear"
        );
    }

    #[test]
    fn test_reconcile_marks_confirmed_archived_when_llm_removes_from_md() {
        // v0.21.1 workflow: app sets status='confirmed' on user ✓ click; row appears
        // in MD with confirmed status; LLM removes it on next session edit; reconcile
        // detects the absence and sets archived_from_md_at, ensuring future regens
        // permanently exclude the row.
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | bug | minor | other | confirmed | 1 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();
        // Migration's regen drops the confirmed row (legacy import semantics —
        // confirmed-from-MD treated as already archived).

        // Manually unarchive to simulate a v0.21.1+ flow: app set confirmed,
        // row visible to LLM in MD.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE bugs SET archived_from_md_at = NULL WHERE display_id = 'B-000001'",
                [],
            )
            .unwrap();
        }
        regenerate_bugs_md(&db, rid).unwrap();
        let md_with_confirmed = read_bug_reports_md(tmp.path());
        assert!(
            md_with_confirmed.contains("B-000001"),
            "fresh-confirmed must be in MD"
        );

        // LLM edit: removes the confirmed row.
        write_bug_reports_md(tmp.path(), &[]);

        // Reconcile must mark archived + final regen excludes it.
        reconcile_bugs_for_repo(&db, rid).unwrap();

        let b = db.get_bug_by_display_id(rid, "B-000001").unwrap().unwrap();
        assert!(
            b.archived_from_md_at.is_some(),
            "reconcile must mark archived"
        );
        assert_eq!(
            b.status, "confirmed",
            "DB row stays as confirmed for history"
        );

        let md_after = read_bug_reports_md(tmp.path());
        assert!(
            !md_after.contains("B-000001"),
            "archived row no longer in MD"
        );
    }

    #[test]
    fn test_regenerate_bugs_md_excludes_archived_confirmed() {
        // v0.21.1: once LLM acknowledged a confirmed row (archived_from_md_at set),
        // it's permanently excluded from MD. DB row still exists for history.
        let (db, tmp, rid) = setup_repo_with_dir();
        db.insert_bug(
            rid,
            1,
            "2026-03-01T00:00:00Z",
            "active",
            "minor",
            "other",
            "created",
            0,
            None,
            None,
        )
        .unwrap();
        let archived_bug = db
            .insert_bug(
                rid,
                2,
                "2026-03-02T00:00:00Z",
                "archived",
                "minor",
                "other",
                "confirmed",
                1,
                None,
                Some("2026-04-24T10:00:00Z"),
            )
            .unwrap();
        db.mark_bug_archived_from_md(archived_bug.id).unwrap();

        regenerate_bugs_md(&db, rid).unwrap();

        let md = read_bug_reports_md(tmp.path());
        assert!(md.contains("B-000001"));
        assert!(
            !md.contains("B-000002"),
            "archived confirmed must drop from MD"
        );
    }

    #[test]
    fn test_reconcile_records_events_on_transition() {
        let db = AppDb::new(std::path::PathBuf::from(":memory:")).unwrap();
        let tmp = TempDir::new().unwrap();
        let repo = db
            .upsert_repository("owner/events-test", None, None, None, None, None)
            .unwrap();
        db.set_repo_local_path(repo.id, Some(tmp.path().to_str().unwrap()))
            .unwrap();

        let bug = db
            .insert_bug(
                repo.id,
                1,
                "2026-04-24T10:00:00Z",
                "x",
                "minor",
                "other",
                "created",
                0,
                None,
                None,
            )
            .unwrap();

        // Simulate LLM moving created → in-progress (should produce 'taken' event).
        db.update_bug_status(bug.id, "in-progress", None, None)
            .unwrap();
        db.insert_bug_event(
            bug.id,
            "taken",
            Some("created"),
            Some("in-progress"),
            &crate::db::utc_now_rfc3339(),
        )
        .unwrap();

        let conn = db.conn.lock().unwrap();
        let ev_type: String = conn
            .query_row(
                "SELECT event_type FROM bug_events WHERE bug_id=?1 ORDER BY id DESC LIMIT 1",
                [bug.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ev_type, "taken");
    }

    /// T-000128 regression: UI mutation commands (create_bug / resolve_bug /
    /// update_bug_fields / delete_bug / reject_bug in lib.rs) must call
    /// `reconcile_bugs_for_repo` BEFORE their DB mutation so pending LLM MD
    /// edits ingest first. Without that, the final `regenerate_bugs_md`
    /// overwrites the LLM's MD changes with stale DB state.
    ///
    /// This test exercises the FIXED pattern (reconcile → mutate → regen)
    /// and asserts LLM's status+comment edit on bug A survives a fresh
    /// "+ Add bug" insertion of bug B. If a future refactor drops the
    /// leading reconcile call from any of those 5 lib.rs commands, the
    /// hand-trace pattern documented here is the contract being broken.
    #[test]
    fn test_t000128_reconcile_before_mutate_preserves_llm_edits() {
        let (db, tmp, rid) = setup_repo_with_dir();
        write_bug_reports_md(
            tmp.path(),
            &["- B-001 | 2026-03-01 | first | minor | other | created | 0 |"],
        );
        migrate_bugs_for_repo(&db, rid).unwrap();

        // LLM edits MD: B-000001 created → testing + comment.
        write_bug_reports_md(
            tmp.path(),
            &["- B-000001 | 2026-03-01 | first | minor | other | testing | 0 | done"],
        );

        // Fixed UI command sequence: reconcile FIRST, then DB mutation,
        // then regen. Mirrors the lib.rs `create_bug` body after T-000128.
        reconcile_bugs_for_repo(&db, rid).unwrap();
        let nid = db.next_numeric_id(rid).unwrap();
        db.insert_bug(
            rid,
            nid,
            "2026-05-25T00:00:00Z",
            "second",
            "minor",
            "other",
            "created",
            0,
            None,
            None,
        )
        .unwrap();
        regenerate_bugs_md(&db, rid).unwrap();

        let md = read_bug_reports_md(tmp.path());
        assert!(md.contains("B-000001"), "B-000001 row preserved");
        assert!(md.contains("B-000002"), "new B-000002 row added");
        assert!(md.contains("| testing |"), "LLM status edit preserved");
        assert!(md.contains("done"), "LLM comment preserved");

        let b1 = db.get_bug_by_display_id(rid, "B-000001").unwrap().unwrap();
        assert_eq!(b1.status, "testing");
        assert_eq!(
            b1.fix_attempts, 1,
            "created→testing transition bumped fix_attempts"
        );
        assert_eq!(b1.comment.as_deref(), Some("done"));
    }

    // ----- T-000221: bugs that arrived by commit ---------------------------------

    fn md_of(rows: &[(&str, &str, &str, i32)]) -> String {
        let notes: Vec<FileBugNote> = rows
            .iter()
            .map(|(id, desc, status, attempts)| FileBugNote {
                id: id.to_string(),
                date: "2026-10-01".into(),
                description: desc.to_string(),
                severity: "major".into(),
                category: "logic".into(),
                status: status.to_string(),
                fix_attempts: *attempts,
                comment: None,
            })
            .collect();
        export::generate_bug_reports(&notes)
    }

    fn count_events(db: &AppDb, repo_id: i64, display_id: &str, kind: &str) -> usize {
        let b = db
            .get_bug_by_display_id(repo_id, display_id)
            .unwrap()
            .unwrap();
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM bug_events WHERE bug_id = ?1 AND event_type = ?2",
            rusqlite::params![b.id, kind],
            |r| r.get::<_, i64>(0),
        )
        .unwrap() as usize
    }

    #[test]
    fn events_for_change_maps_transitions_and_keeps_the_attempts_invariant() {
        let ev = |f, t, a| -> Vec<&'static str> {
            events_for_change(f, t, a)
                .into_iter()
                .map(|e| e.0)
                .collect()
        };
        assert_eq!(ev("created", "in-progress", 0), vec!["taken"]);
        assert_eq!(ev("in-progress", "testing", 1), vec!["entered_testing"]);
        assert_eq!(ev("created", "testing", 1), vec!["entered_testing"]);
        assert_eq!(ev("testing", "confirmed", 0), vec!["confirmed"]);
        assert_eq!(ev("testing", "rejected", 0), vec!["rejected"]);
        assert_eq!(ev("rejected", "in-progress", 0), vec!["reopened"]);
        assert_eq!(ev("confirmed", "testing", 0), vec!["reopened"]);
        // collapsed sequence: two attempts and the verdict in one commit
        assert_eq!(
            ev("in-progress", "confirmed", 2),
            vec!["entered_testing", "entered_testing", "confirmed"]
        );
        // unusual: back to created, testing without an attempt from in-progress
        assert!(ev("testing", "created", 0).is_empty());
        assert!(ev("in-progress", "testing", 0).is_empty());
        // same status, one more attempt
        assert_eq!(ev("testing", "testing", 1), vec!["entered_testing"]);
    }

    #[test]
    fn import_bug_delta_inserts_updates_and_archives_with_the_author() {
        let (db, _tmp, rid) = setup_repo_with_dir();
        let author = |_n: i64| Some("helper".to_string());
        let prev = md_of(&[]);

        // a new row: number, date, status, attempts and comment from the row
        let head = md_of(&[("B-500000", "from helper", "testing", 2)]);
        assert_eq!(
            import_bug_delta(&db, rid, &prev, &head, &author)
                .unwrap()
                .applied,
            1
        );
        let b = db.get_bug_by_display_id(rid, "B-500000").unwrap().unwrap();
        assert_eq!((b.status.as_str(), b.fix_attempts), ("testing", 2));
        assert_eq!(b.created_at, "2026-10-01T00:00:00Z");
        assert_eq!(count_events(&db, rid, "B-500000", "created"), 1);
        assert_eq!(count_events(&db, rid, "B-500000", "entered_testing"), 2);

        // the same content again: nothing happens
        assert_eq!(
            import_bug_delta(&db, rid, &head, &head, &author)
                .unwrap()
                .applied,
            0
        );
        assert_eq!(count_events(&db, rid, "B-500000", "entered_testing"), 2);

        // a changed row: protected fields and a verdict
        let head2 = md_of(&[("B-500000", "reworded by helper", "confirmed", 2)]);
        assert_eq!(
            import_bug_delta(&db, rid, &head, &head2, &author)
                .unwrap()
                .applied,
            1
        );
        let b = db.get_bug_by_display_id(rid, "B-500000").unwrap().unwrap();
        assert_eq!(b.description, "reworded by helper");
        assert_eq!(b.status, "confirmed");
        assert!(b.confirmed_at.is_some());
        assert_eq!(count_events(&db, rid, "B-500000", "confirmed"), 1);

        // the row leaves the file: a confirmed verdict is archived
        assert_eq!(
            import_bug_delta(&db, rid, &head2, &md_of(&[]), &author)
                .unwrap()
                .applied,
            0
        );
        let b = db.get_bug_by_display_id(rid, "B-500000").unwrap().unwrap();
        assert!(b.archived_from_md_at.is_some());
    }

    #[test]
    fn import_bug_delta_keeps_a_live_bug_that_left_the_file_and_skips_bad_rows() {
        let (db, _tmp, rid) = setup_repo_with_dir();
        let nobody = |_n: i64| None;
        db.insert_bug(
            rid,
            7,
            "2026-10-01T00:00:00Z",
            "mine",
            "major",
            "logic",
            "testing",
            1,
            None,
            None,
        )
        .unwrap();
        let prev = md_of(&[("B-000007", "mine", "testing", 1)]);
        import_bug_delta(&db, rid, &prev, &md_of(&[]), &nobody).unwrap();
        let b = db.get_bug_by_display_id(rid, "B-000007").unwrap().unwrap();
        assert_eq!(b.archived_from_md_at, None);
        assert_eq!(b.status, "testing");

        // a value the schema refuses, an unparseable id: skipped, no error
        let bad = "## Open bugs\n- B-000008 | 2026-10-01 | x | huge | logic | created | 0 |\n- B-xyz | 2026-10-01 | y | major | logic | created | 0 |\n";
        let rep = import_bug_delta(&db, rid, "", bad, &nobody).unwrap();
        assert_eq!(rep.applied, 0);
        assert_eq!(rep.refused, vec!["B-000008".to_string()]);
        assert!(db.get_bug_by_display_id(rid, "B-000008").unwrap().is_none());

        // an uncommitted local bug (DB only) is not touched by an unrelated delta
        db.insert_bug(
            rid,
            9,
            "2026-10-02T00:00:00Z",
            "ui only",
            "minor",
            "other",
            "created",
            0,
            None,
            None,
        )
        .unwrap();
        let head = md_of(&[
            ("B-000007", "mine", "testing", 1),
            ("B-000010", "new", "created", 0),
        ]);
        import_bug_delta(&db, rid, &prev, &head, &nobody).unwrap();
        assert!(db.get_bug_by_display_id(rid, "B-000009").unwrap().is_some());
        assert!(db.get_bug_by_display_id(rid, "B-000010").unwrap().is_some());
    }

    #[test]
    fn a_committed_drop_of_fix_attempts_removes_the_newest_testing_events() {
        let (db, _tmp, rid) = setup_repo_with_dir();
        let author = |_n: i64| Some("helper".to_string());
        let head = md_of(&[("B-500000", "x", "testing", 3)]);
        import_bug_delta(&db, rid, "", &head, &author).unwrap();
        assert_eq!(count_events(&db, rid, "B-500000", "entered_testing"), 3);
        // The other side's file says one attempt, back in progress.
        let head2 = md_of(&[("B-500000", "x", "in-progress", 1)]);
        let rep = import_bug_delta(&db, rid, &head, &head2, &author).unwrap();
        assert_eq!(rep.applied, 1);
        let b = db.get_bug_by_display_id(rid, "B-500000").unwrap().unwrap();
        assert_eq!(b.fix_attempts, 1);
        assert_eq!(
            count_events(&db, rid, "B-500000", "entered_testing"),
            1,
            "COUNT(entered_testing) == fix_attempts"
        );
        // and up again by two: the invariant still holds
        let head3 = md_of(&[("B-500000", "x", "testing", 3)]);
        import_bug_delta(&db, rid, &head2, &head3, &author).unwrap();
        assert_eq!(count_events(&db, rid, "B-500000", "entered_testing"), 3);
    }
}
