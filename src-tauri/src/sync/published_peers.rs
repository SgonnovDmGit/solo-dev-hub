//! Reconcile peer-authored companions before the directional mirrors. The
//! caller owns both repository guards and has just rechecked both snapshots.
//! A published tree grants read access only, never permission to edit HEAD.

use super::edit_clocks::{self, value_hash, ClockEntry};
use super::peer_channels::PeerChannelOutcome;
use super::shared::{self, inoutbox::Snapshot};
use crate::db::AppDb;
use crate::models::{Repository, SyncIssue, SyncIssueCode as Code};
use crate::{git_ops, git_sync};
use serde::{Deserialize, Serialize};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

type Names = BTreeSet<String>;
type Outcome = PeerChannelOutcome;

#[derive(Debug)]
enum Block {
    Wait,
    Conflict,
    Error(String),
}

type Check<T> = Result<T, Block>;

impl Block {
    fn report(self, name: &str, out: &mut Outcome) {
        match self {
            Self::Wait => (),
            Self::Conflict => out.errors.push(SyncIssue::new(Code::VersionConflict, name)),
            Self::Error(e) => out
                .errors
                .push(SyncIssue::new(Code::PeerChannelFailed, name).detail(e)),
        }
    }
}

fn error(e: impl std::fmt::Display) -> Block {
    Block::Error(e.to_string())
}

fn safe_component(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', ':', '*', '?', '[', ']', '<', '>', '"', '|'])
        && !name.chars().any(char::is_control)
        && (!super::shared_structure::is_valid_login(stem)
            || super::shared_structure::is_valid_request_login(stem))
        && !name.eq_ignore_ascii_case(".git")
}

/// Borrow just the checked projection; the exchange owns enrollment and
/// pin rechecks. In particular there is no fallback to readers from disk.
#[derive(Clone, Copy)]
struct View<'a> {
    files: &'a BTreeMap<String, Vec<u8>>,
    held: &'a Names,
    deleted: &'a Names,
    tips: &'a BTreeMap<String, String>,
    readers: &'a Names,
    clocks: &'a BTreeMap<String, ClockEntry>,
}

struct Side<'a> {
    db: &'a AppDb,
    repo: &'a Repository,
    root: &'a Path,
    published: Option<View<'a>>,
    writer: OnceCell<Option<shared::ReqClosureSnapshot>>,
}

impl<'a> Side<'a> {
    fn new(db: &'a AppDb, repo: &'a Repository, published: Option<&'a Snapshot>) -> Self {
        Self {
            db,
            repo,
            published: published.map(|s| View {
                files: &s.files,
                held: &s.held,
                deleted: &s.deleted,
                tips: &s.tips,
                readers: &s.readers,
                clocks: &s.clocks,
            }),
            root: Path::new(repo.local_path.as_deref().unwrap_or_default()),
            writer: OnceCell::new(),
        }
    }

    fn lane(&self, kind: &str, other: &Side<'_>) -> Lane<'_> {
        Lane {
            side: self,
            dir: format!(
                "docs/InOutBox/{kind}/{}/",
                other.repo.canonical_folder_name()
            ),
        }
    }

    fn binding(&self) -> Check<String> {
        let import = super::shared_structure::read_shared_import_strict(self.db, self.repo.id)
            .map_err(error)?;
        Ok(value_hash(
            serde_json::json!([
                self.repo.id,
                self.repo.github_id,
                self.repo.github_name,
                self.repo.project_id,
                self.repo.added_at,
                self.repo.role,
                self.repo.canonical_folder_name(),
                self.root,
                self.published.is_some(),
                import.pinned_dev_branch
            ])
            .to_string()
            .as_bytes(),
        ))
    }

    fn check_write(&self, paths: &[String]) -> Check<()> {
        self.check_writer(paths, false)
    }

    fn check_writer(&self, paths: &[String], retry: bool) -> Check<()> {
        let mut scope = paths.to_vec();
        if let Some(s) = self.published {
            // Reuse the enrolled-checkout, protocol and writer checks. This
            // is lazy: a read-only pass needs no writable local branch.
            let writer = self
                .writer
                .get_or_init(|| {
                    shared::req_closure_snapshot(self.db, self.repo, self.root, &[]).ok()
                })
                .as_ref()
                .ok_or(Block::Wait)?;
            let branch = git_ops::current_branch(&writer.git, self.root)
                .ok()
                .flatten()
                .ok_or(Block::Wait)?;
            if !writer.own_checkout
                || &writer.tips != s.tips
                || !s.tips.get(&branch).is_some_and(|base| {
                    base == &writer.head
                        || (retry
                            && git_sync::is_ancestor(&writer.git, self.root, base, &writer.head)
                                .unwrap_or(false)
                            && shared::commits_are_ours(
                                &writer.git,
                                self.root,
                                &writer.head,
                                Some(base),
                                false,
                                false,
                            )
                            .unwrap_or(false))
                })
                || self
                    .db
                    .github_login()
                    .is_none_or(|l| !s.readers.contains(&l.to_ascii_lowercase()))
                || git_sync::rev_parse(&writer.git, self.root, "HEAD")
                    .ok()
                    .flatten()
                    .as_ref()
                    != Some(&writer.head)
            {
                return Err(Block::Wait);
            }
            let tracked = shared::ls_tree(&writer.git, self.root, &writer.head, paths)
                .map_err(|_| Block::Wait)?;
            let mut present = Vec::new();
            for path in paths {
                if self.root.join(path).exists() {
                    if !tracked.contains_key(path) {
                        return Err(Block::Wait);
                    }
                    present.push(path.clone());
                }
            }
            // Even byte-identical content can be a local change relative
            // to this checkout (the winning bytes came from a different
            // branch). Also protect a user's mode-only edit.
            if !present.is_empty() {
                shared::git_bytes(
                    &writer.git,
                    self.root,
                    &[
                        "--literal-pathspecs",
                        "diff",
                        "--no-ext-diff",
                        "--quiet",
                        "HEAD",
                    ],
                    &present,
                )
                .map_err(|_| Block::Wait)?;
            }
            scope.extend(paths.iter().flat_map(|p| edit_clocks::ledger_locations(p)));
        } else if !git_ops::is_git_repo(self.root) {
            return Ok(());
        }
        let git = git_ops::cached_git().ok_or(Block::Wait)?;
        if !super::local_req_closure::staged(&git, self.root, &scope)
            .map_err(|_| Block::Wait)?
            .is_empty()
        {
            return Err(Block::Wait);
        }
        Ok(())
    }
}

struct Lane<'a> {
    side: &'a Side<'a>,
    dir: String,
}

impl Lane<'_> {
    fn rel(&self, name: &str) -> String {
        format!("{}{name}", self.dir)
    }

    fn checked(&self, name: &str) -> Check<String> {
        let rel = self.rel(name);
        if !rel.split('/').all(safe_component)
            || !fs::symlink_metadata(self.side.root).is_ok_and(|m| m.is_dir())
        {
            return Err(Block::Wait);
        }
        edit_clocks::check_clock_parents(self.side.root, &rel).map_err(error)?;
        Ok(rel)
    }

    fn disk(&self, name: &str) -> Check<Option<Vec<u8>>> {
        let rel = self.checked(name)?;
        edit_clocks::read_worktree_file(self.side.root, &rel, Some(edit_clocks::MAX_BYTES))
            .map_err(error)
    }

    fn remove(&self, name: &str) -> Check<()> {
        let path = self.side.root.join(self.checked(name)?);
        fs::remove_file(&path).map_err(error)?;
        if name.contains(".ack/") {
            // An unknown key or a concurrent addition must keep the directory.
            if let Some(dir) = path.parent() {
                let _ = fs::remove_dir(dir);
            }
        }
        Ok(())
    }

    fn read(&self, name: &str) -> Check<Option<Vec<u8>>> {
        let Some(s) = self.side.published else {
            return self.disk(name);
        };
        let rel = self.rel(name);
        if s.held.contains(&rel) {
            return Err(Block::Wait);
        }
        Ok(s.files.get(&rel).cloned())
    }

    fn names(&self, prefix: &str) -> Check<Names> {
        let mut names = Names::new();
        let dir = self.rel(prefix);
        if let Some(s) = self.side.published {
            for path in s.files.keys().chain(s.held).chain(s.deleted) {
                if let Some(name) = path.strip_prefix(&dir).filter(|p| safe_component(p)) {
                    names.insert(name.to_owned());
                }
            }
        }
        // Unpublished local markers can veto an overwrite but never prove
        // consent. Include them even when the published lane is empty.
        self.checked(&format!("{prefix}probe"))?;
        match fs::read_dir(self.side.root.join(dir)) {
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(error(e)),
            Ok(entries) => {
                for entry in entries {
                    let name = entry
                        .map_err(error)?
                        .file_name()
                        .into_string()
                        .map_err(|_| Block::Wait)?;
                    if safe_component(&name) {
                        names.insert(name);
                    }
                }
            }
        }
        Ok(names)
    }

    fn version(&self, name: &str) -> Check<Option<Version>> {
        let rel = self.rel(name);
        Ok(self.read(name)?.map(|bytes| Version {
            hash: value_hash(&bytes),
            clock: self
                .side
                .published
                .and_then(|s| s.clocks.get(&rel))
                .cloned(),
        }))
    }

    fn matches_disk(&self, name: &str, version: Option<&Version>) -> Check<bool> {
        let Some(bytes) = self.disk(name)? else {
            return Ok(version.is_none());
        };
        Ok(version.is_some_and(|v| {
            v.hash == value_hash(&bytes)
                || (self.side.published.is_some()
                    && v.hash == value_hash(&shared::normalize(bytes)))
        }))
    }

    fn write(&self, name: &str, expected: Option<&Version>, bytes: &[u8]) -> Check<bool> {
        self.install(name, expected, bytes, false)
    }

    fn install(
        &self,
        name: &str,
        expected: Option<&Version>,
        bytes: &[u8],
        retry: bool,
    ) -> Check<bool> {
        let rel = self.checked(name)?;
        if self.disk(name)?.as_deref() == Some(bytes) {
            return Ok(false);
        }
        self.side.check_writer(std::slice::from_ref(&rel), retry)?;
        if expected.is_none() {
            if let Some(Some(writer)) = self.side.writer.get() {
                if git_sync::blob_sha_at(&writer.git, self.side.root, &writer.head, &rel)
                    .map_err(|_| Block::Wait)?
                    .is_some()
                {
                    return Err(Block::Wait);
                }
            }
        }
        let path = self.side.root.join(rel);
        let dir = path.parent().ok_or(Block::Wait)?;
        fs::create_dir_all(dir).map_err(error)?;
        self.checked(name)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(error)?;
        temp.write_all(bytes).map_err(error)?;
        if !self.matches_disk(name, expected)? {
            return Err(Block::Conflict);
        }
        if expected.is_some() {
            temp.persist(path).map_err(error)?;
        } else {
            temp.persist_noclobber(path).map_err(error)?;
        }
        Ok(true)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Version {
    hash: String,
    clock: Option<ClockEntry>,
}

type Versions = BTreeMap<String, Option<Version>>;

#[derive(Default, Serialize, Deserialize)]
struct Intent {
    original: [Versions; 2],
    removed: [Names; 2],
    readers: Names,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    binding: String,
    bases: BTreeMap<String, String>,
    #[serde(default)]
    replicas: BTreeMap<String, PactReplica>,
    // An ordinary PACT initiator needs an observed absent -> present
    // transition against a common body AND ack (including absence).
    observed: BTreeMap<String, [Versions; 2]>,
    pending: BTreeMap<String, Intent>,
}

#[derive(Serialize, Deserialize)]
struct PactReplica {
    destination: i64,
    prior: Option<Version>,
    hash: String,
}

// Never publish an unfinished replica as a fresh edit by the recipient.
pub(super) fn pending_pacts(
    db: &AppDb,
    repo: &Repository,
    other: &Repository,
) -> Result<Names, String> {
    let key = format!(
        "inoutbox_peers/v1/{}/{}",
        repo.id.min(other.id),
        repo.id.max(other.id)
    );
    let Some(raw) = db.get_setting(&key).map_err(|e| e.to_string())? else {
        return Ok(Names::new());
    };
    let state: State = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let peer = other.canonical_folder_name();
    Ok(state
        .replicas
        .into_iter()
        .filter(|(_, r)| r.destination == repo.id)
        .map(|(name, _)| format!("docs/InOutBox/pact/{peer}/{name}"))
        .collect())
}

struct Book<'a> {
    db: &'a AppDb,
    key: String,
    state: State,
}

impl<'a> Book<'a> {
    fn load(db: &'a AppDb, a: &Side<'_>, b: &Side<'_>) -> Check<Self> {
        let (lo, hi) = (a.repo.id, b.repo.id);
        let key = format!("inoutbox_peers/v1/{lo}/{hi}");
        let link = db
            .list_peer_links()
            .map_err(error)?
            .into_iter()
            .find(|p| p.repo_a_id == lo && p.repo_b_id == hi)
            .map(|p| p.id);
        let binding = format!("{}:{}:{link:?}", a.binding()?, b.binding()?);
        let mut state: State = db
            .get_setting(&key)
            .map_err(error)?
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(error)?
            .unwrap_or_default();
        if state.binding != binding {
            state = State {
                binding,
                ..State::default()
            };
        }
        Ok(Self { db, key, state })
    }

    fn save(&self) -> Check<()> {
        if self.state.bases.is_empty()
            && self.state.replicas.is_empty()
            && self.state.pending.is_empty()
            && self.state.observed.is_empty()
        {
            return self.db.delete_setting(&self.key).map_err(error);
        }
        let json = serde_json::to_string(&self.state).map_err(error)?;
        self.db.set_setting(&self.key, &json).map_err(error)
    }
}

type Pair<'a> = [Lane<'a>; 2];

fn capture(pair: &Pair<'_>, names: &[String]) -> Check<[Versions; 2]> {
    let side = |lane: &Lane<'_>| {
        names
            .iter()
            .map(|n| Ok((n.clone(), lane.version(n)?)))
            .collect::<Check<Versions>>()
    };
    Ok([side(&pair[0])?, side(&pair[1])?])
}

fn hash(v: &Option<Version>) -> Option<&str> {
    v.as_ref().map(|v| v.hash.as_str())
}

/// Matching bytes on another enrolled branch need not be the same edit.
/// A manual edit can be live before the writer has repaired its ledger.
fn matches_decision(
    lane: &Lane<'_>,
    at: &str,
    name: &str,
    bytes: &[u8],
    expected: &ClockEntry,
) -> Check<bool> {
    let root = lane.side.root;
    let path = lane.rel(name);
    let git = git_ops::cached_git().ok_or(Block::Wait)?;
    if expected.src.starts_with("m:") {
        let log = git_sync::run_ok(
            &git,
            root,
            &[
                "--no-replace-objects",
                "--literal-pathspecs",
                "log",
                "-1",
                "--no-renames",
                "--format=%an%x00%ae%x00%at",
                at,
                "--",
                &path,
            ],
        )
        .map_err(|_| Block::Wait)?;
        let fields: Vec<_> = log.stdout.split(|b| *b == 0).collect();
        if let [author, email, time] = fields.as_slice() {
            let seconds = std::str::from_utf8(time)
                .map_err(error)?
                .trim()
                .parse()
                .map_err(error)?;
            let ledger = super::clock_stamp::committed_edit_delta(
                &path,
                None,
                Some(bytes),
                (author, email),
                seconds,
            )
            .map_err(error)?;
            if ledger.get(edit_clocks::FILE_KEY) == Some(expected) {
                return Ok(true);
            }
        }
    }
    // A service-delivered revision must still carry the exact winning
    // ledger entry at introduction, not merely in today's snapshot.
    let writer = lane
        .side
        .writer
        .get_or_init(|| shared::req_closure_snapshot(lane.side.db, lane.side.repo, root, &[]).ok())
        .as_ref()
        .ok_or(Block::Wait)?;
    Ok(writer
        .file_clock(at, &path)
        .map_err(|_| Block::Wait)?
        .as_ref()
        == Some(expected))
}

/// The marker must still be present on the pinned revision that supplies
/// evidence. Inspect its *addition* tree, not an arbitrary copy of its body.
/// A later touch to any companion disqualifies even an A -> B -> A return.
fn proven_addition(lane: &Lane<'_>, marker: &str, versions: &Versions) -> Check<()> {
    let snapshot = lane.side.published.ok_or(Block::Wait)?;
    let root = lane.side.root;
    let git = git_ops::cached_git().ok_or(Block::Wait)?;
    let path = lane.rel(marker);
    let paths: Vec<_> = versions.keys().map(|n| lane.rel(n)).collect();
    let mut conflict = false;
    for tip in snapshot.tips.values().collect::<BTreeSet<_>>() {
        if git_sync::blob_sha_at(&git, root, tip, &path)
            .map_err(|_| Block::Wait)?
            .is_none()
        {
            continue;
        }
        let log = git_sync::run_ok(
            &git,
            root,
            &[
                "--no-replace-objects",
                "--literal-pathspecs",
                "log",
                "-1",
                "--format=%H",
                "--no-renames",
                "--diff-filter=A",
                tip,
                "--",
                &path,
            ],
        )
        .map_err(|_| Block::Wait)?;
        let add = std::str::from_utf8(&log.stdout).map_err(error)?.trim();
        if add.is_empty() {
            continue;
        }
        let range = format!("{add}..{tip}");
        let later = shared::git_bytes(
            &git,
            root,
            &[
                "--no-replace-objects",
                "--literal-pathspecs",
                "log",
                "--full-history",
                "-1",
                "--format=%H",
                &range,
            ],
            &paths,
        )
        .map_err(|_| Block::Wait)?;
        if !later.is_empty() {
            conflict = true;
            continue;
        }
        let mut matches = true;
        for (name, version) in versions {
            let bytes = git_sync::show_file_capped(
                &git,
                root,
                add,
                lane.rel(name),
                edit_clocks::MAX_BYTES as u64,
            )
            .map_err(|_| Block::Wait)?;
            if bytes.as_ref().map(|b| value_hash(b)).as_deref() != hash(version) {
                matches = false;
                break;
            }
            if let (Some(data), Some(v)) = (bytes, version) {
                let clock = v.clock.as_ref().ok_or(Block::Wait)?;
                if !matches_decision(lane, add, name, &data, clock)? {
                    matches = false;
                    break;
                }
            }
        }
        if matches {
            return Ok(());
        }
        conflict = true;
    }
    Err(if conflict {
        Block::Conflict
    } else {
        Block::Wait
    })
}

/// A receipt, including the negative observations, precedes the first
/// removal. No retry extends it to a file that happened to appear later.
fn close(
    book: &mut Book<'_>,
    pair: &Pair<'_>,
    key: &str,
    body: &str,
    versions: [Versions; 2],
    readers: &Names,
    out: &mut Outcome,
) -> Check<()> {
    let pending = book.state.pending.get(key);
    let first = pending.is_none();
    let original = pending.map_or(&versions, |p| &p.original);
    if pending.is_some_and(|p| &p.readers != readers) {
        return Err(Block::Wait);
    }
    let mut settled = true;
    let mut removals = Vec::new();
    let mut retries = Vec::new();
    for (i, lane) in pair.iter().enumerate() {
        let mut paths = Vec::new();
        for (name, now) in &versions[i] {
            if now.is_some() && original[i].get(name) != Some(now) {
                return Err(Block::Conflict);
            }
        }
        for (name, expected) in &original[i] {
            let now = versions[i].get(name).and_then(Option::as_ref);
            let on_disk = lane.disk(name)?.is_some();
            let removed = pending.is_some_and(|p| p.removed[i].contains(name));
            if on_disk
                && (removed || now.is_none() || !lane.matches_disk(name, expected.as_ref())?)
            {
                return Err(Block::Conflict);
            }
            if first && now.is_some() && !on_disk {
                // A published-only marker may be on another reader's
                // branch. A missing *tracked* file is a local edit.
                let writer = lane.side.published.ok_or(Block::Wait)?;
                let git = git_ops::cached_git().ok_or(Block::Wait)?;
                let branch = git_ops::current_branch(&git, lane.side.root)
                    .ok()
                    .flatten()
                    .ok_or(Block::Wait)?;
                let head = writer.tips.get(&branch).ok_or(Block::Wait)?;
                if git_sync::blob_sha_at(&git, lane.side.root, head, lane.rel(name))
                    .map_err(|_| Block::Wait)?
                    .is_some()
                {
                    return Err(Block::Wait);
                }
            }
            if let Some(s) = lane.side.published {
                if removed && !on_disk && now.is_some() {
                    retries.push((lane.side.repo.id, lane.rel(name), None));
                }
                settled &= now.is_none()
                    && (expected.is_none()
                        || s.deleted.contains(&lane.rel(name))
                        || name.contains(".ack/"));
            }
            paths.push(lane.rel(name));
            if on_disk {
                removals.push((i, name.clone()));
            }
        }
        if first || removals.iter().any(|(side, _)| *side == i) {
            lane.side.check_write(&paths)?;
        }
    }
    out.writes.extend(retries);
    if first {
        book.state.pending.insert(
            key.to_owned(),
            Intent {
                original: versions,
                readers: readers.clone(),
                ..Intent::default()
            },
        );
        book.save()?;
    }
    // Keep the body available while checking companions. In particular a
    // partial deletion cannot turn a later ack into a bound one.
    removals.sort_by_key(|(_, n)| n == body);
    for (i, name) in removals {
        let lane = &pair[i];
        let expected = &book.state.pending[key].original[i];
        let rel = lane.rel(&name);
        lane.side.check_write(std::slice::from_ref(&rel))?;
        if !lane.matches_disk(&name, expected[&name].as_ref())?
            || (name != body
                && lane.disk(body)?.is_some()
                && !lane.matches_disk(body, expected[body].as_ref())?)
        {
            return Err(Block::Conflict);
        }
        lane.remove(&name)?;
        out.writes.push((lane.side.repo.id, rel, None));
        out.pruned += 1;
        book.state.pending.get_mut(key).unwrap().removed[i].insert(name);
        book.save()?;
    }
    if settled {
        let intent = book.state.pending.remove(key).unwrap();
        if key.starts_with("pact/") {
            for name in intent.original[0].keys() {
                book.state.bases.remove(name);
                book.state.replicas.remove(name);
            }
            book.state.observed.remove(body);
        }
        book.save()?;
        out.closed.push(body.to_owned());
    }
    Ok(())
}

/// The last equal bytes, not wall time, select a direction across two
/// independent repositories. Do not advance the base on a disk-only write
/// to a shared side: publication can still be refused.
fn union(book: &mut Book<'_>, pair: &Pair<'_>, name: &str, out: &mut Outcome) -> Check<()> {
    let versions = [pair[0].version(name)?, pair[1].version(name)?];
    let mut retry = None;
    if let Some(replica) = book.state.replicas.get(name) {
        let i = pair
            .iter()
            .position(|lane| lane.side.repo.id == replica.destination)
            .ok_or(Block::Wait)?;
        if hash(&versions[i]) == Some(&replica.hash) {
            book.state.bases.insert(name.into(), replica.hash.clone());
            book.state.replicas.remove(name);
        } else if versions[i] != replica.prior {
            return Err(Block::Conflict);
        } else {
            let bytes = pair[i].disk(name)?.ok_or(Block::Wait)?;
            if value_hash(&bytes) != replica.hash {
                return Err(Block::Wait);
            }
            retry = Some((
                i,
                Version {
                    hash: replica.hash.clone(),
                    clock: None,
                },
            ));
        }
    }
    let (left, right) = (hash(&versions[0]), hash(&versions[1]));
    let base = book.state.bases.get(name).map(String::as_str);
    let from = if let Some((i, _)) = &retry {
        1 - *i
    } else {
        match (left, right) {
            (None, None) => return Ok(()),
            (Some(l), Some(r)) if l == r => {
                book.state.bases.insert(name.to_owned(), l.to_owned());
                return Ok(());
            }
            (Some(_), None) => 0,
            (None, Some(_)) => 1,
            (_, _) if base == left => 1,
            (_, _) if base == right => 0,
            _ => return Err(Block::Conflict),
        }
    };
    let dest = 1 - from;
    let bytes = pair[from].read(name)?.ok_or(Block::Wait)?;
    let current = value_hash(&bytes);
    if hash(&versions[from]) != Some(&current) {
        return Err(Block::Wait);
    }
    let expected = retry.as_ref().map(|(_, v)| v).or(versions[dest].as_ref());
    let written = pair[dest].install(name, expected, &bytes, retry.is_some())?;
    if written || retry.is_some() {
        if pair[dest].side.published.is_some() {
            book.state.replicas.insert(
                name.into(),
                PactReplica {
                    destination: pair[dest].side.repo.id,
                    prior: versions[dest].clone(),
                    hash: current.clone(),
                },
            );
            book.save()?;
        }
        out.writes.push((
            pair[dest].side.repo.id,
            pair[dest].rel(name),
            Some(current.clone()),
        ));
        out.copied += usize::from(written);
    }
    if pair[dest].side.published.is_none() && pair[dest].disk(name)?.as_ref() == Some(&bytes) {
        book.state.bases.insert(name.to_owned(), current);
    }
    Ok(())
}

fn pact(book: &mut Book<'_>, pair: &Pair<'_>, stem: &str, out: &mut Outcome) -> Check<()> {
    let body = format!("{stem}.md");
    let ack = format!("{stem}.ack.md");
    let marker = format!("{stem}.impl.md");
    let key = format!("pact/{body}");
    let names = [body.clone(), ack.clone(), marker.clone()];
    let now = capture(pair, &names)?;
    if book.state.pending.contains_key(&key) {
        return close(book, pair, &key, &body, now, &Names::new(), out);
    }
    let equal = |name: &str| hash(&now[0][name]) == hash(&now[1][name]);
    if now.iter().any(|v| v[&marker].is_some()) {
        for name in &names {
            if !equal(name) && now.iter().all(|v| v[name].is_some()) {
                return Err(Block::Conflict);
            }
        }
        for (i, lane) in pair.iter().enumerate() {
            if now[i][&marker].is_none() {
                continue;
            }
            if now[i][&body].is_none() || (!equal(&ack) && now[i][&ack].is_none()) {
                return Err(Block::Conflict);
            }
            if lane.side.published.is_some() {
                proven_addition(lane, &marker, &now[i])?;
            } else {
                let prior = book.state.observed.get(&body).ok_or(Block::Wait)?;
                if prior[i][&marker].is_some()
                    || (0..2)
                        .any(|j| prior[j][&body] != now[j][&body] || prior[j][&ack] != now[j][&ack])
                {
                    return Err(Block::Conflict);
                }
            }
        }
        return close(book, pair, &key, &body, now, &Names::new(), out);
    }
    for lane in pair {
        if lane.disk(&marker)?.is_some() {
            return Err(Block::Wait);
        }
    }
    book.state.observed.remove(&body);
    for name in [&body, &ack] {
        if let Err(e) = union(book, pair, name, out) {
            e.report(name, out);
        }
    }
    let after = capture(pair, &names)?;
    if after[0][&body].is_some()
        && names
            .iter()
            .all(|n| hash(&after[0][n]) == hash(&after[1][n]))
        && after.iter().all(|v| v[&marker].is_none())
    {
        book.state.observed.insert(body, after);
    }
    Ok(())
}

fn pacts(book: &mut Book<'_>, pair: Pair<'_>, out: &mut Outcome) -> Check<()> {
    let mut names = pair[0].names("")?;
    names.extend(pair[1].names("")?);
    names.extend(
        book.state
            .pending
            .keys()
            .filter_map(|k| k.strip_prefix("pact/").map(str::to_string)),
    );
    names.extend(book.state.observed.keys().cloned());
    let mut stems = Names::new();
    for name in names.iter().filter(|n| n.ends_with(".md")) {
        if name.starts_with("PACT-") {
            let stem = [".impl.md", ".ack.md", ".md"]
                .iter()
                .find_map(|suffix| name.strip_suffix(suffix))
                .unwrap();
            stems.insert(stem.to_owned());
        } else if let Err(e) = union(book, &pair, name, out) {
            e.report(name, out);
        }
    }
    for stem in stems {
        if let Err(e) = pact(book, &pair, &stem, out) {
            e.report(&format!("{stem}.md"), out);
        }
    }
    Ok(())
}

fn readers(lane: &Lane<'_>) -> Names {
    lane.side
        .published
        .map(|s| s.readers.clone())
        .unwrap_or_else(|| {
            Names::from([lane.side.repo.canonical_folder_name().to_ascii_lowercase()])
        })
}

/// A shared sender may already have acknowledgements for the *new*
/// revision. Clear only a marker proven to accompany the previous bytes.
fn reset(
    lane: &Lane<'_>,
    body: &str,
    marker: &str,
    previous: &Version,
    sender: bool,
    out: &mut Outcome,
) -> Check<()> {
    let Some(local) = lane.disk(marker)? else {
        return Ok(());
    };
    if !local.is_empty() {
        return Err(Block::Conflict);
    }
    let rel = lane.rel(marker);
    let body_rel = lane.rel(body);
    if let Some(s) = lane.side.published {
        if sender && s.files.contains_key(&rel) {
            return Ok(());
        }
        lane.side.check_write(&[body_rel.clone(), rel.clone()])?;
        let writer = lane
            .side
            .writer
            .get()
            .and_then(Option::as_ref)
            .ok_or(Block::Wait)?;
        let git = &writer.git;
        let root = lane.side.root;
        if git_sync::blob_sha_at(git, root, &writer.head, &rel)
            .map_err(|_| Block::Wait)?
            .is_none()
        {
            return Err(Block::Wait);
        }
        let log = git_sync::run_ok(
            git,
            root,
            &[
                "--literal-pathspecs",
                "log",
                "-1",
                "--format=%H",
                "--no-renames",
                "--diff-filter=A",
                &writer.head,
                "--",
                &rel,
            ],
        )
        .map_err(|_| Block::Wait)?;
        let add = std::str::from_utf8(&log.stdout).map_err(error)?.trim();
        let old =
            git_sync::show_file_capped(git, root, add, &body_rel, edit_clocks::MAX_BYTES as u64)
                .map_err(|_| Block::Wait)?
                .ok_or(Block::Wait)?;
        if value_hash(&old) != previous.hash {
            return Err(Block::Wait);
        }
    }
    lane.side.check_write(&[body_rel, rel.clone()])?;
    if lane.disk(marker)?.as_deref() != Some(&[]) {
        return Err(Block::Wait);
    }
    lane.remove(marker)?;
    out.writes.push((lane.side.repo.id, rel, None));
    out.pruned += 1;
    Ok(())
}

fn announce(
    book: &mut Book<'_>,
    pair: &Pair<'_>,
    key: &str,
    body: &str,
    out: &mut Outcome,
) -> Check<bool> {
    let expected = readers(&pair[1]);
    let prefix = format!("{body}.ack/");
    let mut keys = pair[0].names(&prefix)?;
    keys.extend(pair[1].names(&prefix)?);
    let mut names = vec![body.to_owned()];
    for key in keys {
        if super::shared_structure::is_valid_request_login(&key)
            || expected.contains(&key.to_ascii_lowercase())
        {
            names.push(format!("{prefix}{key}"));
        }
    }
    let body_versions = [pair[0].version(body)?, pair[1].version(body)?];
    if book.state.pending.contains_key(key) {
        let versions = capture(pair, &names)?;
        close(book, pair, key, body, versions, &expected, out)?;
        return Ok(true);
    }
    let Some(source) = body_versions[0].as_ref() else {
        return Ok(false);
    };
    let Some(target) = body_versions[1].as_ref() else {
        // Never attach orphaned receipt keys to a newly delivered body.
        return Ok(names[1..].iter().any(|n| {
            !matches!(pair[1].read(n), Ok(None)) || !matches!(pair[1].disk(n), Ok(None))
        }));
    };
    let empty = value_hash(&[]);
    if source.hash != target.hash {
        if !pair[1].matches_disk(body, Some(target))? {
            return Err(Block::Wait);
        }
        for name in &names[1..] {
            for (i, lane) in pair.iter().enumerate() {
                reset(lane, body, name, target, i == 0, out)?;
            }
        }
        return Ok(false);
    }
    let versions = capture(pair, &names)?;
    if versions[0][body] != body_versions[0] || versions[1][body] != body_versions[1] {
        return Err(Block::Wait);
    }
    let mut have = Names::new();
    for name in &names[1..] {
        if hash(&versions[1][name]) == Some(&empty) {
            have.insert(name[prefix.len()..].to_ascii_lowercase());
        }
    }
    if !expected.is_empty() && expected.is_subset(&have) {
        if versions.iter().any(|v| {
            names[1..]
                .iter()
                .any(|n| hash(&v[n]).is_some_and(|h| h != empty))
        }) {
            return Err(Block::Conflict);
        }
        close(book, pair, key, body, versions, &expected, out)?;
        return Ok(true);
    }
    for name in &names[1..] {
        if hash(&versions[1][name]) != Some(&empty)
            || !expected.contains(&name[prefix.len()..].to_ascii_lowercase())
            || versions[0][name].is_some()
        {
            continue;
        }
        if !pair[0].matches_disk(body, Some(source))?
            || pair[1].version(body)?.as_ref() != Some(target)
            || pair[1].version(name)? != versions[1][name]
        {
            return Err(Block::Wait);
        }
        if pair[0].write(name, None, &[])? {
            out.writes.push((
                pair[0].side.repo.id,
                pair[0].rel(name),
                Some(value_hash(&[])),
            ));
            out.copied += 1;
        }
    }
    Ok(false)
}

fn done(
    book: &mut Book<'_>,
    pair: &Pair<'_>,
    key: &str,
    body: &str,
    marker: &str,
    out: &mut Outcome,
) -> Check<()> {
    let versions = capture(pair, &[body.to_owned(), marker.to_owned()])?;
    if !book.state.pending.contains_key(key) {
        if versions[0][marker].is_none() || versions[0][body].is_none() {
            return Err(Block::Wait);
        }
        for name in [body, marker] {
            if versions[1][name].is_some() && hash(&versions[0][name]) != hash(&versions[1][name]) {
                return Err(Block::Conflict);
            }
        }
        if pair[0].side.published.is_some() {
            proven_addition(&pair[0], marker, &versions[0])?;
        }
    }
    close(book, pair, key, body, versions, &Names::new(), out)
}

fn direction(book: &mut Book<'_>, pair: Pair<'_>, out: &mut Outcome) -> Check<Names> {
    let prefix = format!("{}/", pair[0].side.repo.id);
    let mut names = pair[0].names("")?;
    names.extend(pair[1].names("")?);
    names.extend(
        book.state
            .pending
            .keys()
            .filter_map(|k| k.strip_prefix(&prefix).map(str::to_string)),
    );
    let mut held = Names::new();
    for body in names.iter().filter(|n| {
        n.ends_with(".md")
            && ![".impl.md", ".done.md", ".response.md", ".ack.md"]
                .iter()
                .any(|s| n.ends_with(s))
    }) {
        let key = format!("{prefix}{body}");
        if body.starts_with("ANNOUNCE-") {
            match announce(book, &pair, &key, body, out) {
                Ok(false) => continue,
                Ok(true) => (),
                Err(e) => e.report(body, out),
            }
            held.insert(body.clone());
        } else if body.starts_with("NOTE-") || body.starts_with("HANDOFF-") {
            let marker = format!("{}.done.md", body.strip_suffix(".md").unwrap());
            if !book.state.pending.contains_key(&key) && !names.contains(&marker) {
                continue;
            }
            if !book.state.pending.contains_key(&key)
                && pair.iter().all(|l| {
                    matches!(l.read(&marker), Ok(None)) && matches!(l.disk(&marker), Ok(None))
                })
            {
                continue;
            }
            held.extend([body.clone(), marker.clone()]);
            if let Err(e) = done(book, &pair, &key, body, &marker, out) {
                e.report(body, out);
            }
        }
    }
    Ok(held)
}

pub(crate) fn reconcile(
    db: &AppDb,
    a: &Repository,
    b: &Repository,
    sa: Option<&Snapshot>,
    sb: Option<&Snapshot>,
    out: &mut PeerChannelOutcome,
) -> (BTreeSet<String>, BTreeSet<String>) {
    if a.id > b.id {
        let (ba, ab) = reconcile(db, b, a, sb, sa, out);
        return (ab, ba);
    }
    let a = Side::new(db, a, sa);
    let b = Side::new(db, b, sb);
    let ab = [a.lane("outbox", &b), b.lane("inbox", &a)];
    let ba = [b.lane("outbox", &a), a.lane("inbox", &b)];
    let hold = |pair: &Pair<'_>| {
        pair.iter()
            .filter_map(|l| l.names("").ok())
            .flatten()
            .filter(|n| {
                n.starts_with("ANNOUNCE-") || n.starts_with("NOTE-") || n.starts_with("HANDOFF-")
            })
            .collect::<Names>()
    };
    let mut book = match Book::load(db, &a, &b) {
        Ok(book) => book,
        Err(e) => {
            e.report("InOutBox", out);
            return (hold(&ab), hold(&ba));
        }
    };
    if let Err(e) = pacts(&mut book, [a.lane("pact", &b), b.lane("pact", &a)], out) {
        e.report("pact", out);
    }
    let mut run = |pair: Pair<'_>| {
        let fallback = hold(&pair);
        direction(&mut book, pair, out).unwrap_or_else(|e| {
            e.report("InOutBox", out);
            fallback
        })
    };
    let result = (run(ab), run(ba));
    if let Err(e) = book.save() {
        e.report("InOutBox", out);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Fixture {
        _dir: tempfile::TempDir,
        db: AppDb,
        a: Repository,
        b: Repository,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
            let project = db.create_project("Test", None, "standard").unwrap();
            let repo = |name: &str| {
                let path = dir.path().join(name);
                fs::create_dir(&path).unwrap();
                let r = db
                    .insert_local_repository(
                        path.to_str().unwrap(),
                        name,
                        Some(project.id),
                        Some("server"),
                    )
                    .unwrap();
                db.get_repository(db.bump_repo_id(r.id)).unwrap()
            };
            let (a, b) = (repo("a"), repo("b"));
            db.add_peer_link(a.id, b.id).unwrap();
            Self {
                _dir: dir,
                db,
                a,
                b,
            }
        }

        fn pair(&self, pact: bool) -> [PathBuf; 2] {
            let dirs = if pact {
                ["pact/b", "pact/a"]
            } else {
                ["outbox/b", "inbox/a"]
            };
            std::array::from_fn(|i| {
                let root = Path::new([&self.a, &self.b][i].local_path.as_deref().unwrap());
                let path = root.join("docs/InOutBox").join(dirs[i]);
                fs::create_dir_all(&path).unwrap();
                path
            })
        }

        // Exercise the state machine independently from the shared writer
        // guard; ordinary production pairs continue to use peer_channels.
        fn apply(&self) -> (Outcome, Names) {
            let mut out = Outcome::default();
            let (_, ab) = reconcile(&self.db, &self.b, &self.a, None, None, &mut out);
            (out, ab)
        }
    }

    const PACT: &str = "PACT-001.md";
    const ACK: &str = "PACT-001.ack.md";
    const IMPL: &str = "PACT-001.impl.md";
    const ANN: &str = "ANNOUNCE-002.md";

    #[derive(Default)]
    struct Published {
        files: BTreeMap<String, Vec<u8>>,
        held: Names,
        deleted: Names,
        tips: BTreeMap<String, String>,
        readers: Names,
        clocks: BTreeMap<String, ClockEntry>,
    }

    impl Published {
        fn side<'a>(&'a self, db: &'a AppDb, repo: &'a Repository) -> Side<'a> {
            Side {
                published: Some(View {
                    files: &self.files,
                    held: &self.held,
                    deleted: &self.deleted,
                    tips: &self.tips,
                    readers: &self.readers,
                    clocks: &self.clocks,
                }),
                ..Side::new(db, repo, None)
            }
        }
    }

    #[test]
    fn published_pact_beats_stale_disk_but_never_a_second_editor() {
        let f = Fixture::new();
        let [a, b] = f.pair(true);
        fs::write(a.join(PACT), "draft").unwrap();
        let pa = format!("docs/InOutBox/pact/b/{PACT}");
        let pb = format!("docs/InOutBox/pact/a/{PACT}");
        let mut left = Published::default();
        let run = |l: &Published, r: Option<&Published>| {
            let a = l.side(&f.db, &f.a);
            let b = r.map_or_else(|| Side::new(&f.db, &f.b, None), |s| s.side(&f.db, &f.b));
            let mut book = Book::load(&f.db, &a, &b).unwrap();
            let mut out = Outcome::default();
            pacts(
                &mut book,
                [a.lane("pact", &b), b.lane("pact", &a)],
                &mut out,
            )
            .unwrap();
            book.save().unwrap();
            out
        };
        left.files.insert(pa.clone(), b"first".to_vec());
        assert_eq!(run(&left, None).copied, 1);
        left.files.insert(pa.clone(), b"second".to_vec());
        assert_eq!(run(&left, None).copied, 1);
        assert_eq!(fs::read(b.join(PACT)).unwrap(), b"second");
        let mut right = Published::default();
        right.files.insert(pb.clone(), b"second".to_vec());
        assert!(run(&left, Some(&right)).errors.is_empty());
        left.files.insert(pa.clone(), b"left".to_vec());
        right.files.insert(pb, b"right".to_vec());
        assert_eq!(
            run(&left, Some(&right)).errors[0].code,
            Code::VersionConflict
        );
        left.held.insert(pa);
        let held = run(&left, Some(&right));
        assert!(held.errors.is_empty());
        assert_eq!(held.copied, 0);
        assert_eq!(fs::read(a.join(PACT)).unwrap(), b"draft");
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn published_marker_uses_its_addition_tree_not_the_later_checkout() {
        use shared::test_support::{configure, g};
        let f = Fixture::new();
        let [a, _] = f.pair(true);
        let root = Path::new(f.a.local_path.as_ref().unwrap());
        g(root, &["init", "-q"]);
        configure(root);
        let mut view = Published::default();
        for (name, bytes) in [(PACT, "first"), (ACK, "accepted"), (IMPL, "")] {
            fs::write(a.join(name), bytes).unwrap();
            let path = format!("docs/InOutBox/pact/b/{name}");
            let delta = crate::sync::clock_stamp::committed_edit_delta(
                &path,
                None,
                Some(bytes.as_bytes()),
                (b"T", b"t@example.com"),
                1_735_689_600,
            )
            .unwrap();
            view.clocks.insert(
                path.clone(),
                delta.get(edit_clocks::FILE_KEY).unwrap().clone(),
            );
            view.files.insert(path, bytes.as_bytes().to_vec());
        }
        g(root, &["add", "docs"]);
        g(
            root,
            &["commit", "-qm", "marker", "--date=2025-01-01T00:00:00Z"],
        );
        let introduction = g(root, &["rev-parse", "HEAD"]);
        for content in ["changed", "accepted"] {
            fs::write(a.join(ACK), content).unwrap();
            g(root, &["commit", "-qam", "revise"]);
        }
        let check = |s: &Published| {
            let left = s.side(&f.db, &f.a);
            let right = Side::new(&f.db, &f.b, None);
            let pair = [left.lane("pact", &right), right.lane("pact", &left)];
            let versions = capture(&pair, &[PACT.into(), ACK.into(), IMPL.into()]).unwrap();
            proven_addition(&pair[0], IMPL, &versions[0])
        };
        view.tips.insert("dev".into(), introduction);
        check(&view).unwrap();
        view.tips
            .insert("dev".into(), g(root, &["rev-parse", "HEAD"]));
        assert!(matches!(check(&view), Err(Block::Conflict)));
    }

    #[test]
    fn only_published_readers_ack_and_a_larger_roster_prevents_close() {
        let f = Fixture::new();
        let [a, b] = f.pair(false);
        let rel = format!("docs/InOutBox/inbox/a/{ANN}");
        let mut published = Published::default();
        published.files.insert(rel.clone(), b"message".to_vec());
        published.readers = Names::from(["owner".into(), "helper".into(), "new".into()]);
        for login in ["Owner", "helper"] {
            published.files.insert(format!("{rel}.ack/{login}"), vec![]);
        }
        fs::write(a.join(ANN), "message").unwrap();
        fs::write(b.join(ANN), "message").unwrap();
        fs::create_dir(b.join(format!("{ANN}.ack"))).unwrap();
        fs::write(b.join(format!("{ANN}.ack/new")), "").unwrap();
        let left = Side::new(&f.db, &f.a, None);
        let right = published.side(&f.db, &f.b);
        let mut book = Book::load(&f.db, &left, &right).unwrap();
        let mut out = Outcome::default();
        let held = direction(
            &mut book,
            [left.lane("outbox", &right), right.lane("inbox", &left)],
            &mut out,
        )
        .unwrap();
        assert!(held.is_empty());
        assert_eq!(out.copied, 2);
        assert!(out.closed.is_empty());
        assert!(a.join(format!("{ANN}.ack/Owner")).exists());
        assert!(a.join(format!("{ANN}.ack/helper")).exists());
        assert!(!a.join(format!("{ANN}.ack/new")).exists());
        assert!(a.join(ANN).exists());
    }

    #[test]
    fn union_has_no_timestamp_fallback_and_no_base_after_relink() {
        let f = Fixture::new();
        let [a, b] = f.pair(true);
        fs::write(a.join(PACT), "left").unwrap();
        fs::write(b.join(PACT), "right").unwrap();
        assert_eq!(f.apply().0.errors[0].code, Code::VersionConflict);
        fs::write(b.join(PACT), "left").unwrap();
        assert_eq!(f.apply().0.copied, 0);
        fs::write(a.join(PACT), "revision").unwrap();
        assert_eq!(f.apply().0.copied, 1);
        assert_eq!(fs::read(b.join(PACT)).unwrap(), b"revision");
        fs::write(b.join(PACT), "another").unwrap();
        f.db.remove_peer_link(f.a.id, f.b.id).unwrap();
        f.db.add_peer_link(f.a.id, f.b.id).unwrap();
        assert_eq!(f.apply().0.errors[0].code, Code::VersionConflict);
        assert_eq!(fs::read(a.join(PACT)).unwrap(), b"revision");
    }

    #[test]
    fn marker_against_changed_body_or_late_ack_holds_the_whole_triple() {
        for (name, value) in [(PACT, "second"), (ACK, "late")] {
            let f = Fixture::new();
            let [a, b] = f.pair(true);
            fs::write(a.join(PACT), "first").unwrap();
            assert_eq!(f.apply().0.copied, 1);
            fs::write(a.join(IMPL), "").unwrap();
            fs::write(b.join(name), value).unwrap();
            let (out, _) = f.apply();
            assert_eq!(out.errors[0].code, Code::VersionConflict);
            assert_eq!((out.copied, out.pruned), (0, 0));
            assert_eq!(fs::read(a.join(PACT)).unwrap(), b"first");
            assert_eq!(fs::read(b.join(name)).unwrap(), value.as_bytes());
            assert!(a.join(IMPL).is_file());
        }
    }

    #[test]
    fn ordinary_marker_requires_observation_and_closes_once() {
        let f = Fixture::new();
        let [a, b] = f.pair(true);
        for dir in [&a, &b] {
            fs::write(dir.join(PACT), "first").unwrap();
            fs::write(dir.join(ACK), "accepted").unwrap();
        }
        fs::write(a.join(IMPL), "").unwrap();
        assert_eq!(f.apply().0.pruned, 0);
        fs::remove_file(a.join(IMPL)).unwrap();
        f.apply();
        fs::write(a.join(IMPL), "").unwrap();
        let (out, _) = f.apply();
        assert_eq!(out.pruned, 5);
        assert_eq!(out.closed, [PACT]);
        assert!(f.apply().0.closed.is_empty());
    }

    #[test]
    fn interrupted_close_never_reseeds_or_adopts_an_intervening_revision() {
        let f = Fixture::new();
        let [a, b] = f.pair(true);
        for dir in [&a, &b] {
            fs::write(dir.join(PACT), "first").unwrap();
            fs::write(dir.join(ACK), "accepted").unwrap();
        }
        fs::write(a.join(IMPL), "").unwrap();
        let left = Side::new(&f.db, &f.a, None);
        let right = Side::new(&f.db, &f.b, None);
        let lanes = [left.lane("pact", &right), right.lane("pact", &left)];
        let mut book = Book::load(&f.db, &left, &right).unwrap();
        let original = capture(&lanes, &[PACT.into(), ACK.into(), IMPL.into()]).unwrap();
        book.state.pending.insert(
            format!("pact/{PACT}"),
            Intent {
                original,
                ..Intent::default()
            },
        );
        book.save().unwrap();
        fs::remove_file(a.join(IMPL)).unwrap();
        fs::write(b.join(ACK), "new").unwrap();
        let (out, _) = f.apply();
        assert_eq!((out.copied, out.pruned), (0, 0));
        assert_eq!(out.errors[0].code, Code::VersionConflict);
        assert_eq!(fs::read(b.join(ACK)).unwrap(), b"new");
        assert!(!a.join(IMPL).exists());
    }

    #[test]
    fn only_sender_can_close_note_and_handoff_and_never_a_req() {
        let f = Fixture::new();
        let [a, b] = f.pair(false);
        for dir in [&a, &b] {
            for kind in ["NOTE", "HANDOFF", "REQ"] {
                fs::write(dir.join(format!("{kind}-1.md")), "hello").unwrap();
                fs::write(dir.join(format!("{kind}-1.done.md")), "").unwrap();
            }
        }
        fs::remove_file(a.join("NOTE-1.done.md")).unwrap();
        let (out, held) = f.apply();
        assert!(held.contains("HANDOFF-1.md"));
        assert_eq!(out.closed, ["HANDOFF-1.md"]);
        for dir in [&a, &b] {
            assert!(dir.join("NOTE-1.md").exists());
            assert!(dir.join("REQ-1.md").exists());
        }
    }

    #[test]
    fn stale_acks_are_reset_before_delivery_not_counted_on_the_new_revision() {
        let f = Fixture::new();
        let [a, b] = f.pair(false);
        let key = format!("{ANN}.ack/b");
        for dir in [&a, &b] {
            fs::create_dir(dir.join(format!("{ANN}.ack"))).unwrap();
            fs::write(dir.join(&key), "").unwrap();
        }
        fs::write(a.join(ANN), "new").unwrap();
        fs::write(b.join(ANN), "old").unwrap();
        let (out, held) = f.apply();
        assert_eq!(out.pruned, 2);
        assert!(held.is_empty());
        for dir in [&a, &b] {
            let receipts = dir.join(format!("{ANN}.ack"));
            assert!(!receipts.exists());
            fs::create_dir(receipts).unwrap();
        }
        fs::write(b.join(ANN), "new").unwrap();
        fs::write(a.join(&key), "").unwrap();
        assert!(f.apply().0.closed.is_empty());
        fs::write(b.join(&key), "").unwrap();
        let (out, held) = f.apply();
        assert_eq!(out.closed, [ANN]);
        assert!(held.contains(ANN));
    }
}
