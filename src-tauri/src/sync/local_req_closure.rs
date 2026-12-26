//! Local REQ closure. No transport-specific path or branch is part of the
//! exchange identity. The Git publication below is ordinary shared sync; a
//! durable local receipt bridges it and the two filesystem teardowns.

use super::edit_clocks::{read_worktree_file, value_hash, ClockEntry, MAX_BYTES};
use super::requirements::{local_legacy_dirs, ReqName};
use super::shared::inoutbox::Snapshot;
use super::{inbox_dir, outbox_dir, shared, PeerChannelOutcome};
use crate::{
    db::AppDb,
    git_ops, git_sync,
    models::{Repository, SyncIssue, SyncIssueCode},
};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

const PREFIX: &str = "req-close/v1/";

/// A REQ marker needs a direct sender commit, not SDH's worktree commit.
/// Never apply the rule to the similarly named PACT marker.
pub(super) fn is_req_marker(rel: &str) -> bool {
    let Some((dir, name)) = rel.rsplit_once('/') else {
        return false;
    };
    ReqName::from_marker(name).is_some()
        && (dir == "docs/backend-requirements"
            || [
                "docs/InOutBox/outbox/",
                "docs/InOutBox/inbox/",
                "docs/client-requirements/",
                "docs/microservice-requirements/",
                "docs/server-requirements/",
            ]
            .iter()
            .any(|prefix| dir.strip_prefix(prefix).is_some_and(safe_component)))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Endpoint {
    id: i64,
    github: Option<String>,
    project: Option<i64>,
}

impl From<&Repository> for Endpoint {
    fn from(repo: &Repository) -> Self {
        Self {
            id: repo.id,
            github: repo.github_name.as_ref().map(|s| s.to_ascii_lowercase()),
            project: repo.project_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LocalRoute {
    sender: Endpoint,
    recipient: Endpoint,
}

impl LocalRoute {
    fn key(&self) -> String {
        format!("{PREFIX}{}/{}", self.sender.id, self.recipient.id)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Receipt {
    /// Git author time of the marker, or the time of the explicit UI action.
    t: i64,
    /// The exact sender artifact that authorized this receipt.
    authority: Authority,
    sender: Vec<CopyFence>,
    recipient: Vec<CopyFence>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Authority {
    SenderMarker {
        path: String,
        commit: String,
        body_sha256: String,
    },
    SenderConfirmation {
        path: String,
        body_sha256: String,
    },
}

impl Authority {
    fn body_hash(&self) -> &str {
        match self {
            Self::SenderMarker { body_sha256, .. }
            | Self::SenderConfirmation { body_sha256, .. } => body_sha256,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CopyFence {
    rel: String,
    hashes: BTreeSet<String>,
    branches_with_copies: BTreeSet<String>,
    /// An artifact and its body must be observed together on a checked tree.
    body_bindings: Vec<(ClockEntry, ClockEntry)>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Pending {
    route: LocalRoute,
    receipts: BTreeMap<ReqName, Receipt>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    waiting: BTreeMap<ReqName, WaitingConfirmation>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PreparedConfirmation {
    t: i64,
    authority: Authority,
    sender: Vec<CopyFence>,
}

#[derive(Debug, Serialize, Deserialize)]
struct WaitingConfirmation {
    prepared: PreparedConfirmation,
    login: Option<String>,
    sender_checkout: PathBuf,
    recipient_checkout: PathBuf,
    sender_shared: bool,
    recipient_paths: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmOutcome {
    Confirmed,
    Queued,
    WaitingForSource,
}

pub(crate) fn is_shared(db: Option<&AppDb>, repo: &Repository) -> bool {
    db.is_some_and(|db| {
        db.get_shared_state(repo.id)
            .map(|s| shared::is_shared_state(&s))
            .unwrap_or(true)
            || super::shared_structure::read_shared_import_strict(db, repo.id)
                .map(|s| s.pinned_dev_branch.is_some())
                .unwrap_or(true)
    }) || repo
        .local_path
        .as_deref()
        .is_some_and(|p| Path::new(p).join(".sdh/project.json").exists())
}

/// Persist observations, never document bytes. One slot per route/path (not
/// per revision): A -> B -> A must not recover an old positive observation.
#[derive(Serialize, Deserialize)]
struct ReplyObservation {
    binding: String,
    revision: String,
    body: Option<String>,
    answer: Option<String>,
    proven: bool,
}

pub(crate) fn reply_revision(clock: &ClockEntry) -> String {
    serde_json::to_string(clock).expect("serializable file clock")
}

fn reply_key(sender: &Repository, recipient: &Repository, rel: &str) -> String {
    format!(
        "inoutbox_reply/v1/{}/{}/{}",
        sender.id,
        recipient.id,
        value_hash(rel.as_bytes())
    )
}

fn reply_binding(
    db: &AppDb,
    sender: &Repository,
    recipient: &Repository,
) -> Result<String, String> {
    let mut bindings = Vec::new();
    for repo in [sender, recipient] {
        let fresh = db.get_repository(repo.id).map_err(|e| e.to_string())?;
        let identity = |r: &Repository| {
            serde_json::json!([
                r.id,
                r.github_id,
                r.github_name,
                r.added_at,
                r.local_path,
                r.project_id,
                r.role,
                r.canonical_folder_name(),
            ])
        };
        if identity(repo) != identity(&fresh) {
            return Err(shared::chronology_wait("REQ endpoint changed"));
        }
        let import = super::shared_structure::read_shared_import_strict(db, repo.id)?;
        bindings.push((identity(repo), import.pinned_dev_branch));
    }
    Ok(value_hash(
        &serde_json::to_vec(&bindings).map_err(|e| e.to_string())?,
    ))
}

fn reply_observation(db: &AppDb, key: &str) -> Result<Option<ReplyObservation>, String> {
    db.get_setting(key)
        .map_err(|e| e.to_string())?
        .map(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
        .transpose()
}

/// Call with `delivering` before replacing the body, and again without it
/// after verifying delivery. A failed delivery or metadata write cannot
/// preserve a previous positive proof. The caller holds the route guards.
pub(crate) fn observe_reply(
    db: &AppDb,
    sender: &Repository,
    recipient: &Repository,
    rel: &str,
    revision: &str,
    answer: Option<&[u8]>,
    delivering: bool,
) -> Result<bool, String> {
    reply_state(
        db,
        sender,
        recipient,
        rel,
        revision,
        answer,
        Some(delivering),
    )
}

/// Status and confirmation checks may consult the transition, but must
/// never advance its baseline. Only delivery records observations.
pub(crate) fn check_reply(
    db: &AppDb,
    sender: &Repository,
    recipient: &Repository,
    rel: &str,
    revision: &str,
    answer: Option<&[u8]>,
) -> Result<bool, String> {
    reply_state(db, sender, recipient, rel, revision, answer, None)
}

fn reply_state(
    db: &AppDb,
    sender: &Repository,
    recipient: &Repository,
    rel: &str,
    revision: &str,
    answer: Option<&[u8]>,
    delivering: Option<bool>,
) -> Result<bool, String> {
    let lane = Lane::new(Some(db), sender, recipient, false).ok_or("invalid REQ route")?;
    let name = ReqName::parse(rel.rsplit('/').next().unwrap_or_default())
        .ok_or("invalid REQ observation")?;
    let paths = lane.recipient.paths(&name);
    if !lane.sender.shared || lane.recipient.shared || rel != paths[0] || revision.is_empty() {
        return Err("unexpected REQ observation route".into());
    }
    let key = reply_key(sender, recipient, rel);
    let binding = reply_binding(db, sender, recipient)?;
    let prior = reply_observation(db, &key)?;
    let body = lane.recipient.read(rel)?.map(|b| value_hash(&b));
    let current = lane.recipient.read(&paths[1])?;
    if current.as_deref() != answer {
        return Err(shared::chronology_wait(
            "REQ answer changed during delivery",
        ));
    }
    let answer = answer.map(value_hash);
    let expected = serde_json::from_str::<ClockEntry>(revision).ok();
    let matches = body.is_some()
        && expected
            .as_ref()
            .is_none_or(|e| !e.del && Some(&e.h) == body.as_ref());
    let proven = delivering != Some(true)
        && matches
        && answer.is_some()
        && prior.is_some_and(|prior| {
            prior.binding == binding
                && prior.revision == revision
                && prior.body == body
                && (prior.proven || prior.answer != answer)
        });
    if delivering.is_none() {
        return Ok(proven);
    }
    let observation = ReplyObservation {
        binding,
        revision: revision.to_owned(),
        body: if matches { body } else { None },
        answer,
        proven,
    };
    db.set_setting(
        &key,
        &serde_json::to_string(&observation).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(proven)
}

struct Side<'a> {
    repo: &'a Repository,
    root: &'a Path,
    dirs: Vec<PathBuf>,
    shared: bool,
    view: Option<&'a Snapshot>,
}

struct Lane<'a> {
    route: LocalRoute,
    sender: Side<'a>,
    recipient: Side<'a>,
    legacy: bool,
}

impl<'a> Lane<'a> {
    fn new(
        db: Option<&AppDb>,
        sender: &'a Repository,
        recipient: &'a Repository,
        legacy: bool,
    ) -> Option<Self> {
        let src = Path::new(sender.local_path.as_deref()?);
        let dst = Path::new(recipient.local_path.as_deref()?);
        let s = sender.canonical_folder_name();
        let r = recipient.canonical_folder_name();
        if sender.id == recipient.id || src == dst || ![&s, &r].iter().all(|n| safe_component(n)) {
            return None;
        }
        let mut sender_dirs = vec![outbox_dir(src, &r)];
        let mut recipient_dirs = vec![inbox_dir(dst, &s)];
        if legacy {
            if let Some((s, r)) = local_legacy_dirs(sender, recipient) {
                sender_dirs.push(s);
                recipient_dirs.push(r);
            }
        }
        Some(Self {
            route: LocalRoute {
                sender: sender.into(),
                recipient: recipient.into(),
            },
            sender: Side {
                repo: sender,
                root: src,
                dirs: sender_dirs,
                shared: is_shared(db, sender),
                view: None,
            },
            recipient: Side {
                repo: recipient,
                root: dst,
                dirs: recipient_dirs,
                shared: is_shared(db, recipient),
                view: None,
            },
            legacy,
        })
    }

    fn shared(&self) -> bool {
        self.sender.shared || self.recipient.shared
    }

    fn pending(&self, db: &AppDb) -> Result<Pending, String> {
        let stored = db
            .get_setting(&self.route.key())
            .map_err(|e| e.to_string())?;
        if let Some(bytes) = stored {
            let pending: Pending = serde_json::from_str(&bytes).map_err(|e| e.to_string())?;
            if pending.route == self.route {
                return Ok(pending);
            }
        }
        Ok(Pending {
            route: self.route.clone(),
            receipts: BTreeMap::new(),
            waiting: BTreeMap::new(),
        })
    }
}

fn safe_component(n: &str) -> bool {
    !n.is_empty() && n != "." && n != ".." && !n.contains(['/', '\\', ':', '*', '?', '[', ']'])
}

impl Side<'_> {
    fn published(&self, db: &AppDb) -> Result<Cow<'_, Snapshot>, String> {
        if let Some(view) = self.view {
            return Ok(Cow::Borrowed(view));
        }
        let git = git_ops::cached_git().ok_or("Git unavailable for REQ closure")?;
        shared::inoutbox::snapshot(db, &git, self.repo, self.root).map(Cow::Owned)
    }

    fn staged(&self, paths: &[String]) -> Result<bool, String> {
        if !self.shared && !git_ops::is_git_repo(self.root) {
            return Ok(false);
        }
        let git = git_ops::cached_git().ok_or("cannot verify REQ index: Git unavailable")?;
        Ok(!staged_artifacts(&git, self.root, paths)?.is_empty())
    }

    fn paths(&self, name: &ReqName) -> Vec<String> {
        self.dirs
            .iter()
            .flat_map(|dir| {
                let base = dir
                    .strip_prefix(self.root)
                    .expect("local REQ dir")
                    .to_string_lossy()
                    .replace('\\', "/");
                name.files().map(move |file| format!("{base}/{file}"))
            })
            .collect()
    }

    fn read(&self, rel: &str) -> Result<Option<Vec<u8>>, String> {
        super::edit_clocks::check_clock_parents(self.root, rel)?;
        read_worktree_file(self.root, rel, Some(MAX_BYTES))
    }

    fn snapshot(
        &self,
        db: &AppDb,
        paths: &[String],
    ) -> Result<Option<shared::ReqClosureSnapshot>, String> {
        let checked = self
            .shared
            .then(|| shared::req_closure_snapshot(db, self.repo, self.root, paths))
            .transpose()?;
        if let (Some(s), Some(view)) = (&checked, self.view) {
            self.check_view(db, s, view)?;
        }
        Ok(checked)
    }

    fn check_view(
        &self,
        db: &AppDb,
        s: &shared::ReqClosureSnapshot,
        view: &Snapshot,
    ) -> Result<(), String> {
        if s.tips != view.tips {
            return Err(shared::chronology_wait("REQ publication changed"));
        }
        view.recheck(db, &s.git, self.repo, self.root)
    }
}

fn save(db: &AppDb, pending: &Pending) -> Result<(), String> {
    let result = if pending.receipts.is_empty() && pending.waiting.is_empty() {
        db.delete_setting(&pending.route.key())
    } else {
        db.set_setting(
            &pending.route.key(),
            &serde_json::to_string(pending).map_err(|e| e.to_string())?,
        )
    };
    result.map_err(|e| e.to_string())
}

fn check_binding(db: &AppDb, lane: &Lane<'_>) -> Result<(), String> {
    for side in [&lane.sender, &lane.recipient] {
        let fresh = db.get_repository(side.repo.id).map_err(|e| e.to_string())?;
        if Endpoint::from(&fresh) != Endpoint::from(side.repo)
            || fresh.local_path != side.repo.local_path
            || fresh.project_id != side.repo.project_id
            || fresh.role != side.repo.role
        {
            return Err("local REQ binding changed; retry sync".into());
        }
    }
    let repos = db.list_all_repos().map_err(|e| e.to_string())?;
    for (host, peer) in [
        (lane.sender.repo, lane.recipient.repo),
        (lane.recipient.repo, lane.sender.repo),
    ] {
        // A folder label is deliberately not part of LocalRoute's identity.
        // If two enrolled counterparts really address that label on this
        // host, there is no way to attribute its marker to either endpoint.
        let label = peer.canonical_folder_name();
        if !shared::inoutbox::allows_address(db, host, &label) {
            return Err(shared::chronology_wait("ambiguous local REQ address"));
        }
        let peer_ids = db.peers_of_repo(host.id).map_err(|e| e.to_string())?;
        for other in repos.iter().filter(|r| {
            r.id != host.id
                && r.id != peer.id
                && r.canonical_folder_name().eq_ignore_ascii_case(&label)
        }) {
            let mut same_lane = peer_ids.iter().any(|r| r.id == other.id);
            if let (Some(a), Some(b)) = (host.project_id, other.project_id) {
                same_lane |= a == b
                    || db
                        .list_project_microservices(a)
                        .map_err(|e| e.to_string())?
                        .contains(&b)
                    || db
                        .list_project_microservices(b)
                        .map_err(|e| e.to_string())?
                        .contains(&a)
                    || db
                        .list_connected_codices(a)
                        .map_err(|e| e.to_string())?
                        .contains(&b)
                    || db
                        .list_connected_codices(b)
                        .map_err(|e| e.to_string())?
                        .contains(&a);
            }
            if same_lane {
                return Err(format!("{label}: ambiguous local REQ counterpart"));
            }
        }
    }
    Ok(())
}

fn repo_guards(lane: &Lane<'_>) -> [std::sync::Arc<std::sync::Mutex<()>>; 2] {
    let mut ids = [lane.sender.repo.id, lane.recipient.repo.id];
    ids.sort_unstable();
    ids.map(shared::specs_policy_guard)
}

pub(super) fn staged(
    git: &git_ops::GitBinary,
    root: &Path,
    paths: &[String],
) -> Result<BTreeSet<String>, String> {
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--cached",
        "--name-only",
        "--no-renames",
        "-z",
        "--",
    ];
    args.extend(paths.iter().map(String::as_str));
    let out = git_sync::run_ok(git, root, &args)?;
    let text = std::str::from_utf8(&out.stdout).map_err(|e| e.to_string())?;
    Ok(text
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect())
}

fn checked_file(
    snapshot: &shared::ReqClosureSnapshot,
    rel: &str,
) -> Result<Option<ClockEntry>, String> {
    snapshot.file_clock(&snapshot.head, rel)
}

pub(super) fn staged_artifacts(
    git: &git_ops::GitBinary,
    root: &Path,
    paths: &[String],
) -> Result<BTreeSet<String>, String> {
    let mut scope = paths.to_vec();
    scope.extend(
        paths
            .iter()
            .flat_map(|p| super::edit_clocks::ledger_locations(p)),
    );
    let index = staged(git, root, &scope)?;
    Ok(paths
        .iter()
        .filter(|p| {
            index.contains(*p)
                || super::edit_clocks::ledger_locations(p).any(|l| index.contains(&l))
        })
        .cloned()
        .collect())
}

/// Reading a receipt or checking a deletion must never *create* a new
/// answer binding. A new observation belongs to normal delivery only.
fn confirmed_reply(
    db: &AppDb,
    lane: &Lane<'_>,
    name: &ReqName,
    body_clock: &ClockEntry,
) -> Result<Option<String>, String> {
    let paths = lane.recipient.paths(name);
    let Some(answer) = lane.recipient.read(&paths[1])? else {
        return Ok(None);
    };
    let proven = check_reply(
        db,
        lane.sender.repo,
        lane.recipient.repo,
        &paths[0],
        &reply_revision(body_clock),
        Some(&answer),
    )?;
    Ok(proven.then(|| value_hash(&answer)))
}

fn restrict_replies(copies: &mut Vec<CopyFence>, reply: &str, allowed: Option<&String>) {
    copies.retain(|c| {
        !c.rel.ends_with(".response.md")
            || (c.rel == reply
                && c.hashes.len() == 1
                && allowed.is_some_and(|h| c.hashes.contains(h)))
    });
}

fn published_pair(
    held: &BTreeSet<String>,
    clocks: &BTreeMap<String, ClockEntry>,
    body: &str,
    reply: &str,
    body_clock: &ClockEntry,
    reply_clock: &ClockEntry,
) -> bool {
    !held.contains(body)
        && !held.contains(reply)
        && clocks.get(body) == Some(body_clock)
        && clocks.get(reply) == Some(reply_clock)
}

fn capture(
    side: &Side<'_>,
    paths: &[String],
    snapshot: Option<&shared::ReqClosureSnapshot>,
    published: Option<&Snapshot>,
    body_hash: &str,
    t: i64,
) -> Result<Vec<CopyFence>, String> {
    if side.staged(paths)? {
        return Err(shared::chronology_wait(
            "staged REQ artifact; closure deferred",
        ));
    }
    let now = chrono::Utc::now().timestamp();
    let mut copies = Vec::new();
    for rel in paths {
        let mut hashes = BTreeSet::new();
        let mut body_bindings = Vec::new();
        let mut branches_with_copies = BTreeSet::new();
        let body = body_for_copy(rel).ok_or("invalid REQ copy path")?;
        if let Some(s) = snapshot {
            if rel.ends_with(".response.md")
                && !published.is_some_and(|v| {
                    s.tips == v.tips
                        && ((v.files.contains_key(rel) && v.files.contains_key(&body))
                            || (v.legacy_clocks.contains_key(rel)
                                && v.legacy_clocks.contains_key(&body)))
                })
            {
                continue;
            }
            let mut conflicting_copy = false;
            for (branch, tip) in &s.tips {
                let body_clock = s.file_clock(tip, &body)?;
                let artifact = if &body == rel {
                    body_clock.clone()
                } else {
                    s.file_clock(tip, rel)?
                };
                let Some(e) = artifact.filter(|e| !e.del && e.t <= t) else {
                    continue; // absent, or already newer than the tombstone
                };
                let Some(bound_body) = body_clock
                    .filter(|b| !b.del && b.h == body_hash && b.t < t && !b.is_quarantined(now))
                else {
                    conflicting_copy = true;
                    break;
                };
                if e.t == t
                    || e.is_quarantined(now)
                    || (rel.ends_with(".response.md")
                        && !published.is_some_and(|v| {
                            published_pair(&v.held, &v.clocks, &body, rel, &bound_body, &e)
                                || published_pair(
                                    &v.held,
                                    &v.legacy_clocks,
                                    &body,
                                    rel,
                                    &bound_body,
                                    &e,
                                )
                        }))
                    || body_bindings
                        .iter()
                        .any(|(a, b)| a != &e || b != &bound_body)
                {
                    conflicting_copy = true;
                    break;
                }
                hashes.insert(e.h.clone());
                let binding = (e, bound_body);
                if !body_bindings.contains(&binding) {
                    body_bindings.push(binding);
                }
                branches_with_copies.insert(branch.clone());
            }
            if conflicting_copy {
                // A FILE_KEY tombstone is path-wide under shared LWW. If it
                // would beat an excluded live value at that same path on
                // another enrolled ref, leave the path to ordinary chronology.
                continue;
            }
        }
        if snapshot.is_none() {
            if let Some(bytes) = side.read(rel)? {
                if side
                    .read(&body)?
                    .is_some_and(|b| value_hash(&b) == body_hash)
                {
                    hashes.insert(value_hash(&bytes));
                }
            }
        }
        if !hashes.is_empty() {
            copies.push(CopyFence {
                rel: rel.clone(),
                hashes,
                branches_with_copies,
                body_bindings,
            });
        }
    }
    Ok(copies)
}

fn sender_confirmation_allowed(
    side: &Side<'_>,
    snapshot: Option<&shared::ReqClosureSnapshot>,
    db: &AppDb,
) -> bool {
    snapshot.map(|s| s.own_checkout).unwrap_or_else(|| {
        // A shared recipient's checkout does not make that install the
        // writer of a separately registered, non-shared sender.
        match side.repo.github_name.as_deref() {
            None => true,
            Some(slug) => db.github_login().is_some_and(|login| {
                super::shared_structure::can_enable_shared(
                    slug,
                    &login,
                    &super::shared_structure::AdminVerified::load(db),
                )
            }),
        }
    })
}

fn prepare_confirmation(
    db: &AppDb,
    lane: &Lane<'_>,
    name: &ReqName,
    explicit: bool,
    published: Option<&Snapshot>,
) -> Result<Option<PreparedConfirmation>, String> {
    let source_paths = lane.sender.paths(name);
    let source = lane.sender.snapshot(db, &source_paths)?;
    let mut revision = None;
    let mut time = None;
    let mut authority = None;
    let mut source_clock = None;
    let now = chrono::Utc::now().timestamp();
    if explicit && !sender_confirmation_allowed(&lane.sender, source.as_ref(), db) {
        return Err("confirm this REQ from the sender's writer checkout".into());
    }
    let fallback = if source.is_some() && published.is_none() {
        Some(lane.sender.published(db)?)
    } else {
        None
    };
    let published = published.or(fallback.as_deref());
    if let (Some(s), Some(view)) = (&source, published) {
        lane.sender.check_view(db, s, view)?;
    }
    let mut sender_revision = None;
    for group in source_paths.chunks_exact(3) {
        let [body, _, marker] = group else {
            unreachable!()
        };
        if let Some(s) = &source {
            let unified = body == &source_paths[0];
            let Some(clock) = s.winner(body)? else {
                continue;
            };
            if unified && published.is_some_and(|v| v.clocks.get(body) != Some(&clock)) {
                return Err(shared::chronology_wait(format!(
                    "{body}: sender revision changed"
                )));
            }
            let (t, evidence) = if explicit {
                if checked_file(s, body)?.as_ref() != Some(&clock)
                    || lane.sender.read(body)?.as_deref().map(value_hash).as_ref() != Some(&clock.h)
                    || !staged_artifacts(&s.git, lane.sender.root, group)?.is_empty()
                {
                    return Err(shared::chronology_wait(format!(
                        "{body}: awaiting current writer"
                    )));
                }
                (
                    now,
                    Authority::SenderConfirmation {
                        path: body.clone(),
                        body_sha256: clock.h.clone(),
                    },
                )
            } else {
                let Some(intent) = s.winner(marker)? else {
                    continue;
                };
                if unified
                    && !published.is_some_and(|v| {
                        v.clocks.get(marker) == Some(&intent) && v.files.contains_key(marker)
                    })
                {
                    continue;
                }
                let mut proof = None;
                for tip in s.tips.values().collect::<BTreeSet<_>>() {
                    if s.file_clock(tip, body)?.as_ref() == Some(&clock)
                        && s.file_clock(tip, marker)?.as_ref() == Some(&intent)
                    {
                        proof = shared::authored_req_marker(
                            &s.git,
                            lane.sender.root,
                            tip,
                            body,
                            marker,
                        )?;
                        if proof.is_some() {
                            break;
                        }
                    }
                }
                let Some((t, commit)) = proof else { continue };
                (
                    t,
                    Authority::SenderMarker {
                        path: marker.clone(),
                        commit,
                        body_sha256: clock.h.clone(),
                    },
                )
            };
            source_clock = Some(clock.t);
            sender_revision = Some(clock);
            time = Some(t);
            authority = Some(evidence);
            break; // a legacy residue cannot override a unified decision
        }
        let Some(body_bytes) = lane.sender.read(body)? else {
            continue;
        };
        let hash = value_hash(&body_bytes);
        let authorized = if explicit {
            Some((
                now,
                Authority::SenderConfirmation {
                    path: body.clone(),
                    body_sha256: hash.clone(),
                },
            ))
        } else if let Some(marker_bytes) = lane.sender.read(marker)? {
            let git = git_ops::cached_git().ok_or("cannot check sender marker: git unavailable")?;
            shared::verify_req_sender_checkout(&git, lane.sender.root, lane.sender.repo)?;
            let head = git_sync::rev_parse(&git, lane.sender.root, "HEAD")?
                .ok_or("commit the marker in the sender repository first")?;
            let marker_hash = value_hash(&marker_bytes);
            let committed = git_sync::show_file_capped(
                &git,
                lane.sender.root,
                &head,
                marker,
                MAX_BYTES as u64,
            )?;
            let clean = staged_artifacts(&git, lane.sender.root, group)?.is_empty()
                && committed
                    .as_deref()
                    .is_some_and(|b| value_hash(b) == marker_hash)
                && git_sync::show_file_capped(
                    &git,
                    lane.sender.root,
                    &head,
                    body,
                    MAX_BYTES as u64,
                )?
                .as_deref()
                .is_some_and(|b| value_hash(b) == hash);
            if clean {
                let proof =
                    shared::authored_req_marker(&git, lane.sender.root, &head, body, marker)?;
                if let Some((t, commit)) = proof {
                    sender_confirmation_allowed(&lane.sender, None, db).then_some((
                        t,
                        Authority::SenderMarker {
                            path: marker.clone(),
                            commit,
                            body_sha256: hash.clone(),
                        },
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let Some((t, evidence)) = authorized else {
            continue;
        };
        if revision.as_ref().is_some_and(|r| r != &hash) {
            return Err(format!(
                "{}: explicit markers bind distinct body revisions",
                name.as_str()
            ));
        }
        revision = Some(hash);
        if time.is_none_or(|prior| t >= prior) {
            time = Some(t);
            authority = Some(evidence);
        }
        if explicit {
            break; // the SyncScreen prefers the unified body to a legacy residue
        }
    }
    let (Some(authority), Some(t)) = (authority, time) else {
        return Ok(None);
    };
    // Sequential changes can share a wall-clock second; the sender's exact
    // committed body and marker ordering establishes the causal floor.
    let t = t.max(source_clock.unwrap_or(t)).saturating_add(1);
    if t > now.saturating_add(super::edit_clocks::MAX_FUTURE_SKEW_SECS) {
        return Err("REQ close intent is dated too far in the future".into());
    }
    let mut sender = capture(
        &lane.sender,
        &source_paths,
        source.as_ref(),
        published,
        authority.body_hash(),
        t,
    )?;
    if let Some(clock) = sender_revision {
        let rel = match &authority {
            Authority::SenderConfirmation { path, .. } => path.clone(),
            Authority::SenderMarker { path, .. } => {
                body_for_copy(path).ok_or("invalid REQ marker")?
            }
        };
        if !sender
            .iter()
            .any(|c| c.rel == rel && c.binds(Some(&clock), Some(&clock)))
        {
            return Err(shared::chronology_wait(format!("{rel}: disputed REQ body")));
        }
        if !lane.recipient.shared {
            let answer = confirmed_reply(db, lane, name, &clock)?;
            if explicit && answer.is_none() {
                return Err(shared::chronology_wait("no bound reply to confirm"));
            }
            restrict_replies(&mut sender, &source_paths[1], answer.as_ref());
        }
    }
    Ok(Some(PreparedConfirmation {
        t,
        authority,
        sender,
    }))
}

fn introduced_reply(
    git: &git_ops::GitBinary,
    root: &Path,
    commit: &str,
    reply: &str,
) -> Result<Option<String>, String> {
    // The last change must itself be an addition in the marker commit.
    // Filtering history by A first would skip intervening revisions.
    let change = git_sync::run_ok(
        git,
        root,
        &[
            "--literal-pathspecs",
            "log",
            "-1",
            "--format=%H",
            "--name-status",
            "--no-renames",
            "-z",
            "HEAD",
            "--",
            reply,
        ],
    )?;
    let mut fields = change.stdout.split(|b| *b == 0);
    if fields.next() != Some(commit.as_bytes())
        || !fields
            .next()
            .is_some_and(|status| status.trim_ascii() == b"A")
        || fields.next() != Some(reply.as_bytes())
    {
        return Ok(None);
    }
    Ok(
        git_sync::show_file_capped(git, root, commit, reply, MAX_BYTES as u64)?
            .as_deref()
            .map(value_hash),
    )
}

fn complete_confirmation(
    db: &AppDb,
    lane: &Lane<'_>,
    target_paths: &[String],
    prepared: &PreparedConfirmation,
) -> Result<Receipt, String> {
    let name = ReqName::parse(target_paths[0].rsplit('/').next().unwrap_or_default())
        .ok_or("invalid REQ receipt path")?;
    let source_paths = lane.sender.paths(&name);
    if lane.sender.staged(&source_paths)? {
        return Err(shared::chronology_wait("sender REQ staged before capture"));
    }
    let target = lane.recipient.snapshot(db, target_paths)?;
    let published = target
        .as_ref()
        .map(|s| {
            let view = lane.recipient.published(db)?;
            lane.recipient.check_view(db, s, &view)?;
            Ok::<_, String>(view)
        })
        .transpose()?;
    let mut recipient = capture(
        &lane.recipient,
        target_paths,
        target.as_ref(),
        published.as_deref(),
        prepared.authority.body_hash(),
        prepared.t,
    )?;
    let mut sender = prepared.sender.clone();
    let answer = if let Some(view) = published.as_deref() {
        // The inbox is the authority for a reply. Neither an outbox replica
        // nor a same-name file next to a reverted body establishes causality.
        let sender_clock = fenced_body(&sender, &source_paths[0]);
        let body_clock = view.clocks.get(&target_paths[0]);
        let reply_clock = view.clocks.get(&target_paths[1]);
        let verified = view.files.get(&target_paths[0]).is_some_and(|body| {
            value_hash(body) == prepared.authority.body_hash()
                && (!lane.sender.shared || sender_clock.is_some())
                && recipient
                    .iter()
                    .any(|copy| copy.rel == target_paths[1] && copy.binds(reply_clock, body_clock))
                && super::reply_proof::verified(
                    db,
                    lane.sender.repo,
                    lane.recipient.repo,
                    name.as_str(),
                    body,
                    sender_clock,
                    body_clock,
                    reply_clock,
                    false,
                )
        });
        reply_clock.filter(|_| verified).map(|e| e.h.clone())
    } else {
        fenced_reply(db, lane, &name, &sender)?
    };
    // A local sender may have committed an exact triple before this install
    // observed the first exchange. Only the response introduced with the
    // marker can authorize cleanup of that sender's historical duplicates.
    let mut marker_answer = None;
    if !lane.sender.shared {
        if let Authority::SenderMarker { commit, path, .. } = &prepared.authority {
            let git = git_ops::cached_git().ok_or("Git unavailable")?;
            let reply = path
                .strip_suffix(".impl.md")
                .ok_or("invalid REQ marker")?
                .to_owned()
                + ".response.md";
            marker_answer = introduced_reply(&git, lane.sender.root, commit, &reply)?;
        }
    }
    let duplicate = |copy: &CopyFence| {
        copy.hashes.len() == 1
            && marker_answer
                .as_ref()
                .is_some_and(|h| copy.hashes.contains(h))
    };
    let confirmed = |copy: &CopyFence, path: &str| {
        copy.rel == path
            && copy.hashes.len() == 1
            && answer.as_ref().is_some_and(|h| copy.hashes.contains(h))
    };
    sender.retain(|copy| {
        !copy.rel.ends_with(".response.md") || confirmed(copy, &source_paths[1]) || duplicate(copy)
    });
    // capture verified each physical legacy pair before projection. A newer
    // canonical body must neither authorize nor be removed by this marker.
    let original = if marker_answer.is_some() {
        lane.sender.read(&source_paths[0])?
    } else {
        None
    };
    recipient.retain(|copy| {
        if !copy.rel.ends_with(".response.md") || confirmed(copy, &target_paths[1]) {
            return true;
        }
        let (Some(bytes), [(reply, body)]) = (original.as_deref(), copy.body_bindings.as_slice())
        else {
            return false;
        };
        !copy.rel.starts_with("docs/InOutBox/")
            && duplicate(copy)
            && super::reply_proof::marker_duplicate(
                db,
                lane.sender.repo,
                lane.recipient.repo,
                name.as_str(),
                bytes,
                body,
                reply,
            )
    });
    Ok(Receipt {
        t: prepared.t,
        authority: prepared.authority.clone(),
        sender,
        recipient,
    })
}

fn fenced_body<'a>(copies: &'a [CopyFence], path: &str) -> Option<&'a ClockEntry> {
    let copy = copies.iter().find(|copy| copy.rel == path)?;
    let [(artifact, body)] = copy.body_bindings.as_slice() else {
        return None;
    };
    (artifact == body).then_some(body)
}

fn fenced_reply(
    db: &AppDb,
    lane: &Lane<'_>,
    name: &ReqName,
    sender: &[CopyFence],
) -> Result<Option<String>, String> {
    let path = &lane.sender.paths(name)[0];
    let Some(body) = fenced_body(sender, path) else {
        return Ok(None);
    };
    confirmed_reply(db, lane, name, body)
}

fn apply_receipt(
    db: &AppDb,
    lane: &Lane<'_>,
    name: &ReqName,
    receipt: &Receipt,
    out: &mut PeerChannelOutcome,
) -> Result<bool, String> {
    if lane.sender.staged(&lane.sender.paths(name))?
        || lane.recipient.staged(&lane.recipient.paths(name))?
    {
        return Ok(false);
    }
    let body = receipt.authority.body_hash();
    let sender_done = apply_side(
        db,
        &lane.sender,
        name,
        &receipt.sender,
        body,
        receipt.t,
        out,
    )?;
    let mut recipient = receipt.recipient.clone();
    if lane.sender.shared && !lane.recipient.shared {
        // Only narrow the saved fence. An answer newly proven after a crash
        // must not be added to the original authorization.
        let answer = fenced_reply(db, lane, name, &receipt.sender)?;
        restrict_replies(
            &mut recipient,
            &lane.recipient.paths(name)[1],
            answer.as_ref(),
        );
    }
    let recipient_done = apply_side(db, &lane.recipient, name, &recipient, body, receipt.t, out)?;
    Ok(sender_done && recipient_done)
}

fn apply_side(
    db: &AppDb,
    side: &Side<'_>,
    name: &ReqName,
    copies: &[CopyFence],
    body_hash: &str,
    t: i64,
    out: &mut PeerChannelOutcome,
) -> Result<bool, String> {
    let paths = side.paths(name);
    let allowed: BTreeSet<_> = paths.iter().map(String::as_str).collect();
    let snapshot = side.snapshot(db, &paths)?;
    if side.staged(&paths)? {
        return Ok(false);
    }
    let mut complete = true;
    // A non-shared side has no checked ref for its companions. Evaluate those
    // while their matching body is still present on disk.
    let is_body = |c: &CopyFence| c.rel.rsplit('/').next() == Some(name.as_str());
    for copy in copies
        .iter()
        .filter(|c| !is_body(c))
        .chain(copies.iter().filter(|c| is_body(c)))
    {
        let rel = &copy.rel;
        if !allowed.contains(rel.as_str()) {
            // Rebinding or rename isn't authority to delete in old folders.
            complete = false;
            continue;
        }
        let dir = rel.rsplit_once('/').ok_or("invalid pending REQ path")?.0;
        let body = format!("{dir}/{}", name.as_str());
        let disk_body = side.read(&body)?;
        let kept_body = disk_body
            .as_ref()
            .is_some_and(|bytes| value_hash(bytes) != body_hash);
        let body_present = disk_body.is_some();
        let bytes = if rel == &body {
            disk_body
        } else {
            side.read(rel)?
        };
        if let Some(s) = &snapshot {
            let mut contested = false;
            let mut pending_removal = false;
            if !copy.body_bindings.is_empty() {
                for (branch, tip) in &s.tips {
                    // Require a tombstone only for a bound copy. Excluded
                    // revisions and unbound live companions do not delay
                    // settlement and never need a repair commit.
                    let body_clock = s.file_clock(tip, &body)?;
                    let live_body = body_clock.as_ref().filter(|e| !e.del);
                    let artifact = if rel == &body {
                        body_clock.clone()
                    } else {
                        s.file_clock(tip, rel)?
                    };
                    // A retry cannot create a path-wide tombstone over an
                    // independent live value added since the first capture.
                    pending_removal |= copy.binds(artifact.as_ref(), live_body);
                    contested |= artifact.as_ref().is_some_and(|e| {
                        !e.del && e.t <= t && (e.t == t || !copy.binds(Some(e), live_body))
                    });
                    complete &= live_body.is_some_and(|e| e.h != body_hash || e.t >= t)
                        || match artifact {
                            Some(e) if e.del => {
                                e.t >= t || !copy.branches_with_copies.contains(branch)
                            }
                            Some(e) => e.t >= t || !copy.binds(Some(&e), live_body),
                            None => !copy.branches_with_copies.contains(branch),
                        };
                }
            }
            if contested || !s.own_checkout {
                // Still count pending published copies, but publication
                // evidence never gives permission to edit a stale checkout.
                continue;
            }
            let head_body = checked_file(s, &body)?;
            let artifact = if rel == &body {
                head_body.clone()
            } else {
                checked_file(s, rel)?
            };
            // A rejected push can leave a committed tombstone in HEAD.
            // Only retry that exact receipt; publish_paths rechecks the
            // entire unpublished range, staged files and the disk absence.
            if pending_removal
                && bytes.is_none()
                && !kept_body
                && (copy.binds(artifact.as_ref(), head_body.as_ref())
                    || artifact.as_ref().is_some_and(|e| e.del && e.t == t))
                && git_sync::rev_parse(&s.git, side.root, "HEAD")?.as_deref() == Some(&s.head)
            {
                out.writes.push((side.repo.id, rel.clone(), None));
                continue;
            }
            if !copy.binds(artifact.as_ref(), head_body.as_ref()) {
                // Do not delete an orphan merely because a byte-identical
                // companion was seen beside the right body on a different ref.
                continue;
            }
            if git_sync::rev_parse(&s.git, side.root, "HEAD")?.as_deref() != Some(&s.head) {
                complete = false;
                continue;
            }
            if bytes
                .as_ref()
                .is_some_and(|bytes| artifact.as_ref().is_none_or(|e| e.h != value_hash(bytes)))
            {
                complete = false;
                continue;
            }
        } else if kept_body || !body_present {
            // Without a checked ref, an unbound local companion must stay;
            // neither it nor an independent body needs publication.
            continue;
        }
        if kept_body {
            complete = false;
            continue;
        }
        if let Some(bytes) = bytes {
            if copy.hashes.contains(&value_hash(&bytes)) {
                if side.staged(&paths)? {
                    return Ok(false);
                }
                std::fs::remove_file(side.root.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
                out.writes.push((side.repo.id, rel.clone(), None));
                out.pruned += 1;
            }
        }
    }
    Ok(complete)
}

impl CopyFence {
    fn binds(&self, artifact: Option<&ClockEntry>, body: Option<&ClockEntry>) -> bool {
        artifact.zip(body).is_some_and(|(artifact, body)| {
            self.body_bindings
                .iter()
                .any(|(a, b)| artifact == a && body == b)
        })
    }
}

/// Lock order: repository guards first, then this one. Its holder may only
/// `try_lock` a repository guard, so a busy checkout never stops the mirrors
/// of other pairs.
static LOCAL_CLOSE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// First step of the local lane. Caller may pass the resolved legacy pair
/// before migration; unified-only peer directions must not infer a legacy
/// client binding from the directory basename.
pub(crate) fn before_mirror(
    db: Option<&AppDb>,
    sender: &Repository,
    recipient: &Repository,
    legacy: &[(&Path, &Path)],
    out: &mut PeerChannelOutcome,
) -> BTreeSet<String> {
    before_mirror_with_snapshot(db, sender, recipient, legacy, out, None, None)
}

/// The exchange can lend both verified views. They are checked again
/// against the exact enrolled tips while both endpoint guards are held.
pub(crate) fn before_mirror_with_snapshot(
    db: Option<&AppDb>,
    sender: &Repository,
    recipient: &Repository,
    legacy: &[(&Path, &Path)],
    out: &mut PeerChannelOutcome,
    sender_view: Option<&Snapshot>,
    recipient_view: Option<&Snapshot>,
) -> BTreeSet<String> {
    if db.is_some_and(|db| super::topology::remote_req::assigned(db, sender, recipient)) {
        return BTreeSet::new();
    }
    let Some(mut lane) = Lane::new(db, sender, recipient, false) else {
        return BTreeSet::new();
    };
    if (sender_view.is_some() && !lane.sender.shared)
        || (recipient_view.is_some() && !lane.recipient.shared)
    {
        return BTreeSet::new();
    }
    lane.sender.view = sender_view;
    lane.recipient.view = recipient_view;
    lane.legacy = !legacy.is_empty();
    for (src, dst) in legacy {
        for side in [&mut lane.sender, &mut lane.recipient] {
            if dst == &side.dirs[0]
                && src.starts_with(side.root)
                && !side.dirs.iter().any(|p| p == src)
            {
                side.dirs.push(src.to_path_buf());
            }
        }
    }
    let _guard = LOCAL_CLOSE.lock().unwrap_or_else(|p| p.into_inner());
    let mut hold = BTreeSet::new();
    let mut names: BTreeSet<_> = lane
        .sender
        .dirs
        .iter()
        .flat_map(|dir| super::fs::scan_impl_files(dir))
        .filter_map(|marker| ReqName::from_marker(&marker))
        .collect();
    let report = |out: &mut PeerChannelOutcome, e: String| {
        if !shared::is_chronology_wait(&e) {
            out.errors.push(
                SyncIssue::new(SyncIssueCode::ReqAutoCloseFailed, sender.display_name()).detail(e),
            );
        }
    };
    if !lane.shared() {
        for name in names {
            let [body, _, marker] = name.files();
            if !lane
                .sender
                .dirs
                .iter()
                .any(|dir| dir.join(&body).is_file() && dir.join(&marker).is_file())
            {
                continue;
            }
            let mut failed = false;
            for dir in lane.sender.dirs.iter().chain(&lane.recipient.dirs) {
                for file in name.files() {
                    let path = dir.join(file);
                    if path.exists() {
                        match std::fs::remove_file(&path) {
                            Ok(()) => out.pruned += 1,
                            Err(e) => {
                                failed = true;
                                report(out, format!("{}: {e}", path.display()));
                            }
                        }
                    }
                }
            }
            if failed {
                hold.extend(name.files());
            } else {
                out.closed.push(body);
            }
        }
        return hold;
    }
    let Some(db) = db else { return hold };
    for side in [&lane.sender, &lane.recipient] {
        if !side.shared {
            continue;
        }
        let directory = side.dirs[0]
            .strip_prefix(side.root)
            .expect("local REQ directory")
            .to_string_lossy()
            .replace('\\', "/");
        match shared::disputed_req_paths(db, side.repo, side.root) {
            Ok(paths) => {
                for path in paths {
                    if let Some((dir, file)) = path.rsplit_once('/') {
                        if dir == directory {
                            hold.insert(file.to_string());
                        }
                    }
                }
            }
            Err(error) => {
                report(out, error);
                // With an unreadable marker, even a queued receipt must not
                // remove the sender's copy before checking the destination.
                for dir in lane.sender.dirs.iter().chain(&lane.recipient.dirs) {
                    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                        let file = entry.file_name().to_string_lossy().into_owned();
                        if file.starts_with("REQ-") {
                            hold.insert(file);
                        }
                    }
                }
                return hold;
            }
        }
    }
    let published = if lane.sender.shared {
        let view = lane.sender.published(db);
        match view {
            Ok(view) => {
                let dir = format!(
                    "docs/InOutBox/outbox/{}/",
                    recipient.canonical_folder_name()
                );
                names.extend(
                    view.files
                        .keys()
                        .filter_map(|path| ReqName::from_marker(path.strip_prefix(&dir)?)),
                );
                Some(view)
            }
            Err(_) => {
                // The exchange surfaces source errors. No fallback to an
                // unverified checkout, including on pending receipt replay.
                hold.extend(names.iter().flat_map(ReqName::files));
                if let Ok(pending) = lane.pending(db) {
                    hold.extend(
                        pending
                            .waiting
                            .keys()
                            .chain(pending.receipts.keys())
                            .flat_map(ReqName::files),
                    );
                }
                return hold;
            }
        }
    } else {
        None
    };
    if names.is_empty() && db.get_setting(&lane.route.key()).ok().flatten().is_none() {
        return hold;
    }
    let guards = repo_guards(&lane);
    let (Ok(_first), Ok(_second)) = (guards[0].try_lock(), guards[1].try_lock()) else {
        hold.extend(names.iter().flat_map(ReqName::files));
        if let Ok(pending) = lane.pending(db) {
            hold.extend(
                pending
                    .waiting
                    .keys()
                    .chain(pending.receipts.keys())
                    .flat_map(ReqName::files),
            );
        }
        return hold;
    };
    if let Err(e) = check_binding(db, &lane) {
        report(out, e);
        hold.extend(names.iter().flat_map(ReqName::files));
        return hold;
    }
    let mut pending = match lane.pending(db) {
        Ok(p) => p,
        Err(e) => {
            report(out, e);
            return hold;
        }
    };
    let waiting_names: Vec<_> = pending.waiting.keys().cloned().collect();
    for name in waiting_names {
        if hold.contains(name.as_str()) {
            continue;
        }
        let waiting = &pending.waiting[&name];
        let Authority::SenderConfirmation { path, body_sha256 } = &waiting.prepared.authority
        else {
            hold.extend(name.files());
            continue;
        };
        let sender_paths = lane.sender.paths(&name);
        let recipient_paths = lane.recipient.paths(&name);
        // The unified pass must not consume a receipt from the hierarchical pass.
        if !lane.legacy && waiting.recipient_paths != recipient_paths {
            hold.extend(name.files());
            continue;
        }
        if waiting.login != db.github_login()
            || !lane
                .sender
                .root
                .canonicalize()
                .is_ok_and(|p| p == waiting.sender_checkout)
            || !lane
                .recipient
                .root
                .canonicalize()
                .is_ok_and(|p| p == waiting.recipient_checkout)
            || lane.sender.shared != waiting.sender_shared
            || !lane.recipient.shared
            || waiting.recipient_paths != recipient_paths
            || !sender_paths.iter().step_by(3).any(|p| p == path)
            || !waiting
                .prepared
                .sender
                .iter()
                .all(|copy| sender_paths.contains(&copy.rel))
        {
            hold.extend(name.files());
            continue;
        }
        match lane.sender.read(path) {
            Ok(Some(bytes)) if value_hash(&bytes) == *body_sha256 => {}
            Ok(_) => {
                let waiting = pending.waiting.remove(&name).expect("pending confirmation");
                if let Err(e) = save(db, &pending) {
                    pending.waiting.insert(name.clone(), waiting);
                    hold.extend(name.files());
                    report(out, e);
                }
                continue;
            }
            Err(e) => {
                hold.extend(name.files());
                report(out, e);
                continue;
            }
        }
        let source = match lane.sender.snapshot(db, &sender_paths) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                hold.extend(name.files());
                report(out, e);
                continue;
            }
        };
        if !sender_confirmation_allowed(&lane.sender, source.as_ref(), db) {
            hold.extend(name.files());
            continue;
        }
        if let Some(source) = &source {
            let proof =
                checked_file(source, path).and_then(|body| {
                    Ok(source.winner(path)? == body
                        && waiting.prepared.sender.iter().any(|copy| {
                            copy.rel == *path && copy.binds(body.as_ref(), body.as_ref())
                        }))
                });
            if !matches!(proof, Ok(true)) {
                hold.extend(name.files());
                if let Err(e) = proof {
                    report(out, e);
                }
                continue;
            }
        }
        match complete_confirmation(db, &lane, &waiting.recipient_paths, &waiting.prepared) {
            Ok(receipt) => {
                let waiting = pending.waiting.remove(&name).expect("pending confirmation");
                pending.receipts.insert(name.clone(), receipt);
                if let Err(e) = save(db, &pending) {
                    pending.receipts.remove(&name);
                    pending.waiting.insert(name.clone(), waiting);
                    hold.extend(name.files());
                    report(out, e);
                }
            }
            Err(e) => {
                hold.extend(name.files());
                report(out, e);
            }
        }
    }
    for name in names {
        if hold.contains(name.as_str())
            || pending.receipts.contains_key(&name)
            || pending.waiting.contains_key(&name)
        {
            continue;
        }
        let receipt = prepare_confirmation(db, &lane, &name, false, published.as_deref()).and_then(
            |prepared| {
                prepared
                    .map(|proof| {
                        complete_confirmation(db, &lane, &lane.recipient.paths(&name), &proof)
                    })
                    .transpose()
            },
        );
        match receipt {
            Ok(Some(receipt)) => {
                pending.receipts.insert(name.clone(), receipt);
                if let Err(e) = save(db, &pending) {
                    pending.receipts.remove(&name);
                    hold.extend(name.files());
                    report(out, e);
                }
            }
            Ok(None) => {}
            Err(e) => {
                hold.extend(name.files());
                report(out, e);
            }
        }
    }
    let mut complete = Vec::new();
    for (name, receipt) in &pending.receipts {
        if hold.contains(name.as_str()) {
            continue;
        }
        // The hierarchical pass resolves both layouts. A second, unified peer
        // pass in the same project must not consume that receipt with fewer paths.
        let layout_complete = lane.legacy
            || [
                (&lane.sender, &receipt.sender),
                (&lane.recipient, &receipt.recipient),
            ]
            .iter()
            .all(|(s, files)| files.iter().all(|c| s.paths(name).contains(&c.rel)));
        let before = out.pruned;
        let result = if layout_complete {
            apply_receipt(db, &lane, name, receipt, out)
        } else {
            Ok(false)
        };
        // A dirty body is not a verified reopening. Keep the mirror frozen
        // while old branch copies can still return, even if an independently
        // edited file now occupies one side of the pair.
        if !matches!(result, Ok(true)) {
            hold.extend(name.files());
        }
        match result {
            Ok(true) => complete.push(name.clone()),
            Ok(false) => {}
            Err(e) => report(out, e),
        }
        if out.pruned > before {
            out.closed.push(name.as_str().to_owned());
        }
    }
    if !complete.is_empty() {
        for name in complete {
            pending.receipts.remove(&name);
        }
        if let Err(e) = save(db, &pending) {
            report(out, e);
        }
    }
    hold
}

#[cfg(test)]
pub(crate) fn confirm(
    db: &AppDb,
    sender: &Repository,
    recipient: &Repository,
    filename: &str,
) -> Result<ConfirmOutcome, String> {
    confirm_checked(db, sender, recipient, filename, || Ok(()))
}

pub(crate) fn confirm_checked(
    db: &AppDb,
    sender: &Repository,
    recipient: &Repository,
    filename: &str,
    validate: impl FnOnce() -> Result<(), String>,
) -> Result<ConfirmOutcome, String> {
    if sender.id == recipient.id {
        return Err("invalid self-addressed REQ".into());
    }
    if super::topology::remote_req::assigned(db, sender, recipient) {
        return Err("confirm this REQ in its exact remote exchange lane".into());
    }
    let name = ReqName::parse(filename).ok_or("invalid REQ filename")?;
    let Some(lane) = Lane::new(Some(db), sender, recipient, true) else {
        return Err("no local REQ route for this confirmation".into());
    };
    let guards = repo_guards(&lane);
    let _bindings = guards
        .each_ref()
        .map(|g| g.lock().unwrap_or_else(|p| p.into_inner()));
    let _guard = LOCAL_CLOSE.lock().unwrap_or_else(|p| p.into_inner());
    check_binding(db, &lane)?;
    validate()?;
    if !lane.shared() {
        super::requirements::confirm_pair(sender, recipient, filename)?;
        return Ok(ConfirmOutcome::Confirmed);
    }
    let prepared = match prepare_confirmation(db, &lane, &name, true, None) {
        Ok(proof) => proof.ok_or("no sender body to confirm")?,
        Err(e) if shared::is_chronology_wait(&e) => return Ok(ConfirmOutcome::WaitingForSource),
        Err(e) => return Err(e),
    };
    let paths = lane.recipient.paths(&name);
    let mut pending = lane.pending(db)?;
    if pending.receipts.contains_key(&name) || pending.waiting.contains_key(&name) {
        return Ok(ConfirmOutcome::Queued);
    }
    let receipt = match complete_confirmation(db, &lane, &paths, &prepared) {
        Ok(receipt) => receipt,
        Err(e) if shared::is_chronology_wait(&e) && lane.recipient.shared => {
            // An older, already proved receipt may still be publishing. Do not
            // replace it with a receipt that has not acquired recipient fences.
            if pending.receipts.contains_key(&name) {
                return Ok(ConfirmOutcome::Queued);
            }
            pending.waiting.insert(
                name,
                WaitingConfirmation {
                    prepared,
                    login: db.github_login(),
                    sender_checkout: lane.sender.root.canonicalize().map_err(|e| e.to_string())?,
                    recipient_checkout: lane
                        .recipient
                        .root
                        .canonicalize()
                        .map_err(|e| e.to_string())?,
                    sender_shared: lane.sender.shared,
                    recipient_paths: paths,
                },
            );
            save(db, &pending)?;
            return Ok(ConfirmOutcome::Queued);
        }
        Err(e) => return Err(e),
    };
    pending.waiting.remove(&name);
    pending.receipts.insert(name.clone(), receipt);
    save(db, &pending)?;
    let receipt = &pending.receipts[&name];
    let mut out = PeerChannelOutcome::default();
    Ok(if apply_receipt(db, &lane, &name, receipt, &mut out)? {
        ConfirmOutcome::Confirmed
    } else {
        ConfirmOutcome::Queued
    })
}

#[derive(Default)]
pub(super) struct DeletionFences(BTreeMap<String, (i64, Vec<(ClockEntry, ClockEntry)>)>);

impl DeletionFences {
    /// A newer or unattributed revision is not authorized by a retry.
    pub(super) fn for_path(
        &self,
        path: &str,
        prior: Option<&ClockEntry>,
        body: Option<&ClockEntry>,
    ) -> Result<Option<i64>, String> {
        let Some((t, bindings)) = self.0.get(path) else {
            return Ok(None);
        };
        if prior.zip(body).is_some_and(|(artifact, body)| {
            bindings.iter().any(|(a, b)| (artifact, body) == (a, b))
        }) {
            Ok(Some(*t))
        } else {
            Err(format!(
                "{path}: pending closure does not bind the parent revision"
            ))
        }
    }

    pub(super) fn contains(&self, path: &str) -> bool {
        self.0.contains_key(path)
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }
}

pub(super) fn body_for_copy(rel: &str) -> Option<String> {
    let (dir, file) = rel.rsplit_once('/')?;
    let body = file
        .strip_suffix(".response.md")
        .or_else(|| file.strip_suffix(".impl.md"))
        .map(|stem| format!("{stem}.md"))
        .unwrap_or_else(|| file.to_owned());
    ReqName::parse(&body)?;
    Some(format!("{dir}/{body}"))
}

/// The ordinary shared writer calls this under its repository guard. These
/// facts restrict a deletion's clock; they cannot generate a deletion on
/// their own or authorize pushing a branch.
pub(super) fn deletion_fences(db: &AppDb, repo: &Repository) -> Result<DeletionFences, String> {
    let endpoint = Endpoint::from(repo);
    let conn = db.conn.lock().unwrap();
    let mut stmt = conn
        .prepare("SELECT value FROM settings WHERE key GLOB ?1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([format!("{PREFIX}*")], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut result = DeletionFences::default();
    for row in rows {
        let pending: Pending =
            serde_json::from_str(&row.map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        for receipt in pending.receipts.into_values() {
            let copies = if endpoint == pending.route.sender {
                receipt.sender
            } else if endpoint == pending.route.recipient {
                receipt.recipient
            } else {
                continue;
            };
            for copy in copies {
                if copy.body_bindings.is_empty() {
                    continue;
                }
                result
                    .0
                    .entry(copy.rel)
                    .and_modify(|existing| {
                        // Ambiguous overlap (e.g. legacy flat path rebound to
                        // another endpoint) may not silently increase authority.
                        existing.0 = existing.0.min(receipt.t);
                        existing
                            .1
                            .retain(|binding| copy.body_bindings.contains(binding));
                    })
                    .or_insert((receipt.t, copy.body_bindings));
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::shared::test_support::{configure, g, gb, write};

    #[test]
    fn author_intent_is_specific_to_req_paths() {
        for dir in [
            "docs/InOutBox/outbox/peer",
            "docs/InOutBox/inbox/peer",
            "docs/backend-requirements",
            "docs/microservice-requirements/peer",
            "docs/server-requirements/peer",
            "docs/client-requirements/peer",
        ] {
            assert!(is_req_marker(&format!("{dir}/REQ-001_x.impl.md")));
            assert!(!is_req_marker(&format!("{dir}/PACT-001_x.impl.md")));
            assert!(!is_req_marker(&format!("{dir}/REQ-001_x.response.md")));
        }
        assert!(!is_req_marker("docs/InOutBox/pact/peer/REQ-001_x.impl.md"));
    }

    #[test]
    fn ordinary_reply_needs_an_observed_transition_and_the_original_fence() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("reply.db");
        let db = AppDb::new(db_path.clone()).unwrap();
        let add = |name: &str| {
            let root = tmp.path().join(name);
            std::fs::create_dir(&root).unwrap();
            let r = db
                .insert_local_repository(root.to_str().unwrap(), name, None, None)
                .unwrap();
            db.get_repository(db.bump_repo_id(r.id)).unwrap()
        };
        let sender = add("sender");
        let recipient = add("peer");
        db.set_shared_mode(sender.id, true).unwrap();
        let root = Path::new(recipient.local_path.as_deref().unwrap());
        let name = ReqName::parse("REQ-141_exact.md").unwrap();
        let dir = "docs/InOutBox/inbox/sender";
        let [body, answer, _] = name.files().map(|p| format!("{dir}/{p}"));
        let clock = |text: &str, t| ClockEntry {
            h: value_hash(text.as_bytes()),
            t,
            src: "published".into(),
            del: false,
        };
        let a = clock("A", 10);
        let b = clock("B", 11);
        let again = clock("A", 12);
        let observe = |db: &AppDb, clock: &ClockEntry, delivering| {
            let bytes = std::fs::read(root.join(&answer)).ok();
            observe_reply(
                db,
                &sender,
                &recipient,
                &body,
                &reply_revision(clock),
                bytes.as_deref(),
                delivering,
            )
        };
        write(root, &body, "A");
        write(root, &answer, "unknown");
        assert!(!observe(&db, &a, false).unwrap());
        assert!(!observe(&db, &a, false).unwrap());
        write(root, &answer, "answer to A");
        let key = reply_key(&sender, &recipient, &body);
        let baseline = db.get_setting(&key).unwrap();
        assert!(check_reply(
            &db,
            &sender,
            &recipient,
            &body,
            &reply_revision(&a),
            Some(b"answer to A"),
        )
        .unwrap());
        assert_eq!(db.get_setting(&key).unwrap(), baseline);
        assert!(observe(&db, &a, false).unwrap());
        assert!(!observe(&db, &b, true).unwrap());
        write(root, &body, "B");
        drop(db);
        let db = AppDb::new(db_path).unwrap();
        assert!(!observe(&db, &b, false).unwrap());
        assert!(!observe(&db, &b, false).unwrap());
        std::fs::remove_file(root.join(&answer)).unwrap();
        assert!(!observe(&db, &b, false).unwrap());
        write(root, &answer, "answer to B");
        assert!(observe(&db, &b, false).unwrap());
        let lane = Lane::new(Some(&db), &sender, &recipient, false).unwrap();
        let paths = lane.recipient.paths(&name);
        let mut saved = capture(&lane.recipient, &paths, None, None, &b.h, 15).unwrap();
        let verified = confirmed_reply(&db, &lane, &name, &b).unwrap();
        restrict_replies(&mut saved, &answer, verified.as_ref());
        assert!(saved.iter().any(|copy| copy.rel == answer));
        write(root, &answer, "another answer to B");
        assert!(observe(&db, &b, false).unwrap());
        let updated = confirmed_reply(&db, &lane, &name, &b).unwrap();
        restrict_replies(&mut saved, &answer, updated.as_ref());
        assert!(!saved.iter().any(|copy| copy.rel == answer));
        assert!(!observe(&db, &again, true).unwrap());
        write(root, &body, "A");
        assert!(!observe(&db, &again, false).unwrap());
        assert!(confirmed_reply(&db, &lane, &name, &a).unwrap().is_none());
        db.conn
            .lock()
            .unwrap()
            .execute_batch("PRAGMA query_only = ON")
            .unwrap();
        assert!(observe(&db, &b, true).is_err());
    }

    #[test]
    fn confirmation_waiting_for_a_busy_checkout_does_not_stop_other_pairs() {
        use std::sync::{mpsc, Arc};
        use std::time::{Duration, Instant};
        let tmp = tempfile::tempdir().unwrap();
        let db = Arc::new(AppDb::new(":memory:".into()).unwrap());
        let add = |name: &str, role: &str| {
            let root = tmp.path().join(name);
            std::fs::create_dir(&root).unwrap();
            let r = db
                .insert_local_repository(root.to_str().unwrap(), name, None, Some(role))
                .unwrap();
            db.get_repository(db.bump_repo_id(r.id)).unwrap()
        };
        let (sender, busy) = (add("sender", "client"), add("busy", "server"));
        let pair = (add("left", "client"), add("right", "server"));
        let outbox = outbox_dir(&tmp.path().join("sender"), "busy");
        write(&outbox, "REQ-001.md", "body");
        write(&outbox, "REQ-001.response.md", "answer");

        let guard = shared::specs_policy_guard(busy.id);
        let hold = guard.lock().unwrap();
        let idle = Arc::strong_count(&guard);
        let (tx, confirmed) = mpsc::channel();
        let from = db.clone();
        std::thread::spawn(move || {
            tx.send(confirm(&from, &sender, &busy, "REQ-001.md"))
                .unwrap();
        });
        let limit = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&guard) == idle {
            assert!(Instant::now() < limit, "confirmation did not start");
            std::thread::yield_now();
        }
        let (tx, mirrored) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = PeerChannelOutcome::default();
            before_mirror(Some(&db), &pair.0, &pair.1, &[], &mut out);
            tx.send(()).unwrap();
        });
        let mirrored = mirrored.recv_timeout(Duration::from_secs(10));
        assert!(confirmed.try_recv().is_err(), "the checkout is still busy");
        drop(hold);
        assert_eq!(
            confirmed.recv_timeout(Duration::from_secs(10)),
            Ok(Ok(ConfirmOutcome::Confirmed))
        );
        mirrored.expect("another pair waited for the busy checkout");
    }

    #[test]
    fn held_or_reverted_publication_never_authorizes_a_reply() {
        let original = ClockEntry {
            h: value_hash(b"A"),
            t: 10,
            src: "author".into(),
            del: false,
        };
        let reply = ClockEntry {
            h: value_hash(b"answer"),
            t: 11,
            ..original.clone()
        };
        let mut clocks = BTreeMap::from([
            ("body".into(), original.clone()),
            ("reply".into(), reply.clone()),
        ]);
        let mut held = BTreeSet::new();
        let valid = |held: &BTreeSet<String>, clocks: &BTreeMap<String, ClockEntry>| {
            published_pair(held, clocks, "body", "reply", &original, &reply)
        };
        assert!(valid(&held, &clocks));
        held.insert("reply".into());
        assert!(!valid(&held, &clocks));
        held.clear();
        clocks.get_mut("body").unwrap().t = 13;
        assert!(!valid(&held, &clocks), "A -> B -> A has a different clock");
    }

    #[test]
    #[ignore = "spawns git: slow on Windows"]
    fn ordinary_index_blocks_capture_and_preserves_a_saved_receipt_for_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        g(root, &["init", "-qb", "own"]);
        configure(root);
        let db = AppDb::new(":memory:".into()).unwrap();
        let r = db
            .insert_local_repository(root.to_str().unwrap(), "peer", None, None)
            .unwrap();
        let repo = db.get_repository(db.bump_repo_id(r.id)).unwrap();
        let side = Side {
            repo: &repo,
            root,
            dirs: vec![inbox_dir(root, "sender")],
            shared: false,
            view: None,
        };
        let name = ReqName::parse("REQ-142_index.md").unwrap();
        let paths = side.paths(&name);
        let hash = value_hash(b"body");
        write(root, &paths[0], "body");
        g(root, &["add", &paths[0]]);
        g(root, &["commit", "-qm", "body"]);
        write(root, &paths[1], "answer");
        let saved = capture(&side, &paths, None, None, &hash, 25).unwrap();
        g(root, &["add", &paths[1]]);
        let index = g(root, &["write-tree"]);
        assert!(capture(&side, &paths, None, None, &hash, 25).is_err());
        let mut out = PeerChannelOutcome::default();
        assert!(!apply_side(&db, &side, &name, &saved, &hash, 25, &mut out).unwrap());
        assert_eq!(g(root, &["write-tree"]), index);
        assert!(root.join(&paths[0]).exists() && root.join(&paths[1]).exists());
        g(root, &["commit", "-qm", "answer"]);
        assert!(apply_side(&db, &side, &name, &saved, &hash, 25, &mut out).unwrap());
        assert_eq!(out.pruned, 2);
    }

    #[test]
    #[ignore = "spawns git: slow on Windows"]
    fn capture_leaves_contested_paths_and_orphans_out_of_the_tombstones() {
        use crate::sync::edit_clocks::{encoded_ledger_path, ClockLedger, FILE_KEY};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        g(root, &["init", "-qb", "own"]);
        configure(root);
        let body = "docs/InOutBox/inbox/sender/REQ-141_exact.md";
        let reply = "docs/InOutBox/inbox/sender/REQ-141_exact.response.md";
        let orphan = "docs/InOutBox/inbox/sender/REQ-142_orphan.impl.md";
        let duplicate = "docs/client-requirements/sender/REQ-141_exact.md";
        let emit = |path: &str, bytes: &str, t| {
            write(root, path, bytes);
            let mut ledger = ClockLedger::new(path);
            ledger.stamp(
                FILE_KEY,
                ClockEntry {
                    t,
                    src: "fixture".into(),
                    h: value_hash(bytes.as_bytes()),
                    del: false,
                },
            );
            write(
                root,
                &encoded_ledger_path(path).unwrap(),
                &ledger.serialize().unwrap(),
            );
        };
        for path in [body, duplicate] {
            emit(path, "original\n", 110);
        }
        emit(reply, "same answer bytes\n", 111);
        emit(orphan, "", 112);
        g(root, &["add", "."]);
        g(
            root,
            &[
                "commit",
                "-qm",
                "publish original copies and unbound marker",
            ],
        );
        let own = g(root, &["rev-parse", "HEAD"]);
        g(root, &["switch", "-qc", "participant"]);
        emit(body, "independent\n", 115);
        g(
            root,
            &["commit", "-qam", "publish genuine independent edit"],
        );
        let participant = g(root, &["rev-parse", "HEAD"]);
        g(root, &["switch", "-q", "own"]);
        let db = AppDb::new(root.join("capture-fixture.db")).unwrap();
        let repo = db
            .upsert_repository("recipient/peer", None, None, None, None, None)
            .unwrap();
        let side = Side {
            repo: &repo,
            root,
            dirs: vec![],
            shared: true,
            view: None,
        };
        // Narrow capture-level check of pinned Git trees. The World E2E separately
        // exercises the real enrollment and writer-evidence checks.
        let snapshot = shared::ReqClosureSnapshot {
            git: gb(),
            root: root.into(),
            head: own.clone(),
            tips: BTreeMap::from([("own".into(), own), ("participant".into(), participant)]),
            own_checkout: true,
            replayed: BTreeMap::new(),
        };
        let copies = capture(
            &side,
            &[body.into(), reply.into(), orphan.into(), duplicate.into()],
            Some(&snapshot),
            None,
            &value_hash(b"original\n"),
            120,
        )
        .unwrap();
        assert_eq!(
            copies.iter().map(|c| c.rel.as_str()).collect::<Vec<_>>(),
            vec![duplicate]
        );
    }

    #[test]
    #[ignore = "spawns git: slow on Windows"]
    fn marker_must_add_not_modify_a_duplicate_response() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = git_ops::cached_git().unwrap();
        let reply = "docs/InOutBox/outbox/api/REQ-001.response.md";
        g(root, &["init", "-qb", "own"]);
        configure(root);
        let commit = |contents: &str| {
            write(root, reply, contents);
            g(root, &["add", reply]);
            g(root, &["commit", "-qm", "response"]);
            g(root, &["rev-parse", "HEAD"])
        };
        let added = commit("A\n");
        assert_eq!(
            introduced_reply(&git, root, &added, reply).unwrap(),
            Some(value_hash(b"A\n"))
        );
        let modified = commit("B\n");
        assert_eq!(
            introduced_reply(&git, root, &modified, reply).unwrap(),
            None
        );
        commit("A\n");
        assert_eq!(introduced_reply(&git, root, &added, reply).unwrap(), None);
    }

    #[test]
    #[ignore = "spawns git: slow on Windows"]
    fn marker_proof_requires_sender_delta_and_the_same_body_revision() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        const BODY: &str = "docs/InOutBox/outbox/peer/REQ-141_exact.md";
        const MARKER: &str = "docs/InOutBox/outbox/peer/REQ-141_exact.impl.md";
        const OTHER: &str = "docs/InOutBox/outbox/other/REQ-141_exact.impl.md";
        g(d, &["init", "-qb", "own"]);
        configure(d);
        write(d, BODY, "body v1\n");
        g(d, &["add", "."]);
        g(d, &["commit", "-qm", "authored body"]);
        let base = g(d, &["rev-parse", "HEAD"]);
        let proof = |marker| {
            let head = g(d, &["rev-parse", "HEAD"]);
            shared::authored_req_marker(&gb(), d, &head, BODY, marker).unwrap()
        };
        write(d, MARKER, "");
        assert_eq!(
            proof(MARKER),
            None,
            "an untracked disk marker is not a delta"
        );
        g(d, &["add", MARKER]);
        assert_eq!(proof(MARKER), None, "a staged clone is not proof");
        g(d, &["commit", "-qm", "close v1"]);
        let (authorized, _) = proof(MARKER).expect("a manual sender addition binds v1");
        assert!(authorized > 0);
        assert_eq!(proof(OTHER), None);
        write(d, BODY, "body v2\n");
        g(d, &["commit", "-qam", "reopen v2"]);
        assert_eq!(proof(MARKER), None);
        write(d, BODY, "body v1\n");
        g(d, &["commit", "-qam", "reopen with the original bytes"]);
        assert_eq!(
            proof(MARKER),
            None,
            "same bytes do not erase the intervening revision"
        );

        g(d, &["switch", "-qc", "other-participant", &base]);
        write(d, MARKER, "");
        g(d, &["add", MARKER]);
        g(
            d,
            &[
                "-c",
                "user.name=Solo Dev Hub",
                "-c",
                "user.email=noreply@solodevhub.app",
                "commit",
                "-qm",
                "chore(sdh-sync): sync shared files",
                "-m",
                "SDH-Participant: other-participant",
            ],
        );
        assert_eq!(
            proof(MARKER),
            None,
            "a transported outbox copy cannot close"
        );
    }

    #[test]
    #[ignore = "spawns git: slow on Windows"]
    fn marker_waiting_for_chronology_is_retained_without_sync_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let origin = root.join("origin.git");
        let sender_root = root.join("sender");
        let recipient_root = root.join("recipient");
        for path in [&origin, &sender_root, &recipient_root] {
            std::fs::create_dir(path).unwrap();
        }
        g(&origin, &["init", "--bare", "-q"]);
        g(&sender_root, &["init", "-qb", "dev"]);
        configure(&sender_root);
        g(
            &sender_root,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        g(&sender_root, &["commit", "--allow-empty", "-qm", "base"]);

        let db = AppDb::new(root.join("waiting.db")).unwrap();
        let add = |slug, path: &Path| {
            let repo = db
                .upsert_repository(slug, None, None, None, None, None)
                .unwrap();
            let id = db.bump_repo_id(repo.id);
            db.set_repo_local_path(id, path.to_str()).unwrap();
            db.get_repository(id).unwrap()
        };
        let sender = add("Owner/source", &sender_root);
        let recipient = add("Owner/peer", &recipient_root);
        db.set_shared_mode(sender.id, true).unwrap();
        let name = ReqName::parse("REQ-141_exact.md").unwrap();
        let [body, _, marker] = name.files();
        let outbox = outbox_dir(&sender_root, "peer");
        write(&outbox, &body, "the sender's exact revision\n");
        write(&outbox, &marker, "");
        let mut result = PeerChannelOutcome::default();

        let held = before_mirror(Some(&db), &sender, &recipient, &[], &mut result);
        assert_eq!(held, BTreeSet::from(name.files()));
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(result.closed.is_empty());
        assert!(outbox.join(body).is_file());
        assert!(outbox.join(marker).is_file());
    }

    #[test]
    #[ignore = "spawns git: slow on Windows"]
    fn explicit_confirmation_survives_restart_without_authorizing_a_changed_body() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let origin = root.join("origin.git");
        let sender_root = root.join("sender");
        let recipient_root = root.join("recipient");
        for path in [&origin, &sender_root, &recipient_root] {
            std::fs::create_dir(path).unwrap();
        }
        g(&origin, &["init", "--bare", "-q"]);
        g(&recipient_root, &["init", "-qb", "dev"]);
        configure(&recipient_root);
        g(
            &recipient_root,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        g(&recipient_root, &["commit", "--allow-empty", "-qm", "base"]);

        let db_path = root.join("waiting.db");
        let db = AppDb::new(db_path.clone()).unwrap();
        let sender = db
            .insert_local_repository(sender_root.to_str().unwrap(), "sender", None, None)
            .unwrap();
        let sender = db.get_repository(db.bump_repo_id(sender.id)).unwrap();
        let recipient = db
            .upsert_repository("Owner/peer", None, None, None, None, None)
            .unwrap();
        let recipient_id = db.bump_repo_id(recipient.id);
        db.set_repo_local_path(recipient_id, recipient_root.to_str())
            .unwrap();
        db.set_shared_mode(recipient_id, true).unwrap();
        let recipient = db.get_repository(recipient_id).unwrap();
        let name = ReqName::parse("REQ-141_exact.md").unwrap();
        let body = name.as_str();
        let outbox = outbox_dir(&sender_root, "peer");
        let inbox = inbox_dir(&recipient_root, "sender");
        write(&outbox, body, "reviewed version\n");
        write(&inbox, body, "reviewed version\n");
        assert_eq!(
            confirm(&db, &sender, &recipient, body),
            Ok(ConfirmOutcome::Queued)
        );
        drop(db);
        let db = AppDb::new(db_path).unwrap();
        let mut result = PeerChannelOutcome::default();
        assert_eq!(
            before_mirror(Some(&db), &sender, &recipient, &[], &mut result),
            BTreeSet::from(name.files())
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(outbox.join(body).is_file() && inbox.join(body).is_file());
        assert_eq!(deletion_fences(&db, &recipient).unwrap().paths().count(), 0);

        write(&outbox, body, "new version\n");
        let held = before_mirror(Some(&db), &sender, &recipient, &[], &mut result);
        assert!(held.is_empty());
        assert!(result.closed.is_empty());
        assert_eq!(
            std::fs::read_to_string(outbox.join(body)).unwrap(),
            "new version\n"
        );
        assert_eq!(
            std::fs::read_to_string(inbox.join(body)).unwrap(),
            "reviewed version\n"
        );
    }

    #[test]
    fn persisted_fence_remains_bound_after_database_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("fixture.db");
        let db = AppDb::new(db_path.clone()).unwrap();
        let repo = db
            .upsert_repository("sender/main", None, None, None, None, None)
            .unwrap();
        let peer = db
            .upsert_repository("recipient/peer", None, None, None, None, None)
            .unwrap();
        let route = LocalRoute {
            sender: (&repo).into(),
            recipient: (&peer).into(),
        };
        let name = ReqName::parse("REQ-141_exact.md").unwrap();
        let rel = "docs/InOutBox/outbox/peer/REQ-141_exact.md";
        let reply = "docs/InOutBox/outbox/peer/REQ-141_exact.response.md";
        let h = value_hash(b"body v1");
        let original = ClockEntry {
            t: 110,
            h: h.clone(),
            src: "test".into(),
            del: false,
        };
        let answer = ClockEntry {
            t: 115,
            h: value_hash(b"same answer bytes"),
            ..original.clone()
        };
        let pending = Pending {
            route,
            waiting: BTreeMap::new(),
            receipts: BTreeMap::from([(
                name,
                Receipt {
                    t: 121,
                    authority: Authority::SenderConfirmation {
                        path: rel.into(),
                        body_sha256: h.clone(),
                    },
                    sender: [(rel, &original), (reply, &answer)]
                        .map(|(rel, artifact)| CopyFence {
                            rel: rel.into(),
                            hashes: BTreeSet::from([artifact.h.clone()]),
                            branches_with_copies: BTreeSet::from(["own".into()]),
                            body_bindings: vec![(artifact.clone(), original.clone())],
                        })
                        .into(),
                    recipient: vec![],
                },
            )]),
        };
        save(&db, &pending).unwrap();
        drop(db); // process restart between teardown and checked publication
        let db = AppDb::new(db_path).unwrap();
        let fences = deletion_fences(&db, &repo).unwrap();
        assert_eq!(
            fences
                .for_path(rel, Some(&original), Some(&original))
                .unwrap(),
            Some(121)
        );
        let reopened = ClockEntry {
            t: 122,
            ..original.clone()
        };
        let independent = ClockEntry {
            t: 112,
            h: value_hash(b"independent body"),
            ..original.clone()
        };
        assert_eq!(
            fences
                .for_path(reply, Some(&answer), Some(&original))
                .unwrap(),
            Some(121)
        );
        assert!(fences
            .for_path(reply, Some(&answer), Some(&independent))
            .is_err());
        assert!(fences
            .for_path(reply, Some(&answer), Some(&reopened))
            .is_err());
        assert!(fences.for_path(reply, Some(&answer), None).is_err());
        assert_eq!(
            fences
                .for_path(
                    "docs/InOutBox/outbox/other/REQ-141_exact.md",
                    Some(&reopened),
                    Some(&reopened),
                )
                .unwrap(),
            None
        );
        assert!(deletion_fences(&db, &peer)
            .unwrap()
            .paths()
            .next()
            .is_none());
        assert!(db.get_setting(&pending.route.key()).unwrap().is_some());
    }
}
