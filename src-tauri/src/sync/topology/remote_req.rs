//! Product-side registration and recovery for the remote REQ lane. The
//! exchange ref is transport, not authorization or the local worktree ledger.
use super::{
    exchange::{
        Approval, Binding, Checkpoint, CloseVia, Continuity, ReqName, RequestRevision, Revision,
        Side,
    },
    privacy::{Evidence, EvidenceRequest, RepoIdentity, Visibility},
    Identity, Route,
};
use crate::{db::AppDb, git_ops::GitBinary, models::Repository};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

mod registration;
mod shared_lane;
mod sync_pass;
pub(crate) use registration::{
    approve, prepare, review_status, Registration, Review, ReviewStatus,
};
pub(crate) use shared_lane::PublicReview;
pub(crate) use sync_pass::{
    confirm, issue, list, publish_public, run_project, set_revoked, RouteStatus,
};

const PREFIX: &str = "remote_req.v1.";
const PUBLIC_DRAFT: &str = "remote_req.public_draft.v1.";
const CREDENTIAL_KEY: &str = "remote_req.credentials.v1";
// Production windows bound how long a single interactive evidence answer
// may authorize network operations. Test builds widen them far beyond any
// multi-minute choreography: the fixtures answer evidence through the same
// submit path but cannot re-answer inside a loaded CI runner's pass the way
// the interactive application does, and no test derives meaning from wall
// clock expiry itself — absence of a submission is what they assert.
#[cfg(not(test))]
const FRESH: Duration = Duration::from_secs(90);
#[cfg(test)]
const FRESH: Duration = Duration::from_secs(3600);
#[cfg(not(test))]
const RETRY: Duration = Duration::from_secs(15);
#[cfg(test)]
const RETRY: Duration = Duration::from_secs(3600);
// Avoid competing network passes. Revocation and all command mutations use
// short authority fences and never acquire this lock.
static SYNC_PASS: Mutex<()> = Mutex::new(());
static PAT_CHANGE: Mutex<()> = Mutex::new(());

pub(crate) fn is_internal_setting(key: &str) -> bool {
    key.starts_with(PREFIX)
        || key.starts_with(PUBLIC_DRAFT)
        || key == CREDENTIAL_KEY
        || key.starts_with("remote_req_fence:")
}

pub(crate) fn on_login_change(db: &AppDb, login: &str) -> Result<(), String> {
    let mut runtime = db.remote_req.0.lock().unwrap();
    let mut conn = db.conn.lock().unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let old = credentials(&tx)?;
    let state = if old.epoch.starts_with("changing:") {
        "changing"
    } else if old.epoch.starts_with("disabled:") {
        "disabled"
    } else {
        "ready"
    };
    put_setting(&tx, "github_login", login)?;
    put_setting(&tx, CREDENTIAL_KEY, &format!("{state}:{}", Uuid::new_v4()))?;
    tx.commit().map_err(db_error)?;
    runtime.clear();
    drop(conn);
    drop(runtime);
    db.topology_privacy.clear();
    Ok(())
}

/// Invalidate before touching the keyring. The durable transition also
/// excludes stale evidence/spawns on another connection to this installation.
/// No authority lock is held while the keyring is doing I/O.
pub(crate) fn change_pat(
    db: &AppDb,
    delete: bool,
    change: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    change_pat_for_login(db, delete, None, change)
}

pub(crate) fn change_pat_for_login(
    db: &AppDb,
    delete: bool,
    login: Option<&str>,
    change: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let _keyring = PAT_CHANGE.lock().unwrap();
    let was_disabled = credential_transition(db, "changing", None)?.starts_with("disabled:");
    db.topology_privacy.clear();
    let result = change();
    let disabled = if result.is_ok() { delete } else { was_disabled };
    credential_transition(
        db,
        if disabled { "disabled" } else { "ready" },
        if result.is_ok() { login } else { None },
    )?;
    db.topology_privacy.clear();
    result
}

fn credential_transition(db: &AppDb, state: &str, login: Option<&str>) -> Result<String, String> {
    let mut runtime = db.remote_req.0.lock().unwrap();
    let mut conn = db.conn.lock().unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let before = credentials(&tx)?.epoch;
    if let Some(login) = login {
        put_setting(&tx, "github_login", login)?;
    }
    put_setting(&tx, CREDENTIAL_KEY, &format!("{state}:{}", Uuid::new_v4()))?;
    tx.commit().map_err(db_error)?;
    runtime.clear();
    Ok(before)
}

fn put_setting(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO settings(key,value) VALUES (?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        rusqlite::params![key, value],
    )
    .map_err(db_error)?;
    Ok(())
}

pub(crate) fn invalidate_admin(db: &AppDb, repo: &str, login: &str) {
    let mut runtime = db.remote_req.0.lock().unwrap();
    runtime.retain(|_, probe| {
        !(probe.anchor.owner.eq_ignore_ascii_case(login)
            && probe.anchor.pointer.anchor.eq_ignore_ascii_case(repo)
            || probe.req.account.eq_ignore_ascii_case(login)
                && probe.req.destination.eq_ignore_ascii_case(repo))
    });
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Link {
    version: u32,
    anchor: Identity,
    server: String,
    microservice: String,
    server_id: Option<i64>,
    microservice_id: Option<i64>,
    anchor_id: Option<i64>,
}

impl Link {
    fn route(&self, reverse: bool) -> Route {
        let (a, b) = if reverse {
            (&self.microservice, &self.server)
        } else {
            (&self.server, &self.microservice)
        };
        Route {
            sender: a.clone(),
            recipient: b.clone(),
        }
    }

    fn repos(&self) -> Vec<RepoIdentity> {
        let mut result = vec![
            RepoIdentity {
                full_name: self.server.clone(),
                github_id: self.server_id,
            },
            RepoIdentity {
                full_name: self.microservice.clone(),
                github_id: self.microservice_id,
            },
        ];
        if let Some(anchor) = result
            .iter_mut()
            .find(|r| r.full_name == self.anchor.pointer.anchor)
        {
            if anchor.github_id.is_none() {
                anchor.github_id = self.anchor_id;
            }
        } else {
            result.push(RepoIdentity {
                full_name: self.anchor.pointer.anchor.clone(),
                github_id: self.anchor_id,
            });
        }
        result
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Installed {
    link: Link,
    project_id: i64,
    local_id: i64,
    account_id: i64,
    login: String,
    parent: bool,
    /// Both sides and the canonical anchor must still have the visibility
    /// reviewed at consent; an endpoint widening is not an implicit renewal.
    audiences: BTreeMap<String, Visibility>,
    approvals: [Approval; 2],
    #[serde(default)]
    consent_generation: Uuid,
    /// The source generation being withdrawn by the current revocation,
    /// preserved across the disarm that replaces the live one. The shared
    /// descriptor of a *different* live generation belongs to a newer
    /// grant and is outside this withdrawal entirely. Absent only in rows
    /// persisted before generation-preserving revocation.
    #[serde(default)]
    pub(super) withdrawn_generation: Option<Uuid>,
    /// A renewed private checkout must not infer new intent from existing files.
    #[serde(default)]
    renewed_private: bool,
    revoked: bool,
    status: String,
    /// Per direction: the source control is remotely confirmed inactive or
    /// absent / the exchange withdrawal is verifiably published. Completion
    /// is tracked per component precisely because the two converge
    /// independently; terminal revocation requires all four.
    #[serde(default)]
    revocation_source_done: [bool; 2],
    #[serde(default)]
    revocation_exchange_done: [bool; 2],
    #[serde(default)]
    refs: [[Option<String>; 2]; 2],
    #[serde(default)]
    public_documents: [BTreeMap<ReqName, Revision>; 2],
    #[serde(default)]
    documents: [BTreeMap<ReqName, Document>; 2],
}

#[derive(Clone, Serialize, Deserialize)]
struct Document {
    checkpoint: Checkpoint,
    /// The last body observed from the checked exchange. A reply typed
    /// against this body is never implicitly attached to a replacement.
    observed: Option<Revision>,
    body: Option<Revision>,
    response: Option<Replica>,
    reply: Option<Replica>,
    #[serde(default)]
    quarantined_reply: Option<Revision>,
    close: Option<QueuedClose>,
    pending: Option<LocalChange>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
struct Replica {
    body: Revision,
    text: Revision,
}

#[derive(Clone, Serialize, Deserialize)]
struct QueuedClose {
    #[serde(default)]
    consent: Uuid,
    request: RequestRevision,
    via: CloseVia,
    marker: Option<Revision>,
}

#[derive(Clone, Serialize, Deserialize)]
struct LocalChange {
    artifact: Artifact,
    before: Option<Revision>,
    after: Option<Revision>,
    body: Option<Revision>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Artifact {
    Body,
    Response,
    Marker,
}

impl Document {
    fn new(binding: &Binding, name: &ReqName) -> Self {
        Self {
            checkpoint: Checkpoint::new(binding, name),
            observed: None,
            body: None,
            response: None,
            reply: None,
            quarantined_reply: None,
            close: None,
            pending: None,
        }
    }
}

impl Installed {
    fn side(&self, reverse: bool) -> Side {
        if self.parent != reverse {
            Side::Sender
        } else {
            Side::Recipient
        }
    }

    fn peer(&self) -> &str {
        if self.parent {
            &self.link.microservice
        } else {
            &self.link.server
        }
    }

    fn local(&self) -> &str {
        if self.parent {
            &self.link.server
        } else {
            &self.link.microservice
        }
    }

    fn key(&self) -> Result<String, String> {
        key(&self.link, self.local_id)
    }

    /// Consent for this route is withdrawn, whether by the user's explicit
    /// action or by the authoritative tombstone observed on this writer's
    /// own lane. A fresh generation makes any later approval a distinct
    /// renewal, the crossing permission is gone, and all completion
    /// bookkeeping restarts.
    fn disarm(&mut self) {
        self.revoked = true;
        self.withdrawn_generation = Some(self.consent_generation);
        self.consent_generation = Uuid::new_v4();
        self.status = "revocation queued".into();
        self.public_documents = Default::default();
        self.revocation_source_done = [false, false];
        self.revocation_exchange_done = [false, false];
    }

    /// Terminal revocation: every per-direction component — the remotely
    /// confirmed source control and the published exchange withdrawal — is
    /// verifiably done. One predicate for the terminal skip, the renewal
    /// gate and probe scheduling, so a legacy row without the arrays can
    /// never slip through a status-string check.
    pub(super) fn revocation_complete(&self) -> bool {
        self.revocation_source_done == [true, true] && self.revocation_exchange_done == [true, true]
    }

    /// These files cannot share a basename-only directory with a legacy
    /// local peer. Remote and local lanes may each have `org/ms` and `other/ms`.
    fn local_lane(&self, reverse: bool) -> Result<String, String> {
        let side = if self.side(reverse) == Side::Sender {
            "outbox"
        } else {
            "inbox"
        };
        Ok(format!(
            "docs/remote-req/{side}/{}",
            self.link.route(reverse).key()?
        ))
    }
}

fn key(link: &Link, local_id: i64) -> Result<String, String> {
    Ok(format!("{PREFIX}{local_id}.{}", link.route(false).key()?))
}

struct Row {
    installed: Installed,
    raw: String,
}

fn rows(db: &AppDb) -> Result<Vec<Row>, String> {
    let conn = db.conn.lock().unwrap();
    rows_with(&conn)
}

fn rows_with(conn: &Connection) -> Result<Vec<Row>, String> {
    let mut stmt = conn
        .prepare("SELECT key, value FROM settings WHERE key GLOB 'remote_req.v1.*'")
        .map_err(db_error)?;
    let stored = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(db_error)?;
    stored
        .map(|r| {
            let (key, raw) = r.map_err(db_error)?;
            let installed: Installed =
                serde_json::from_str(&raw).map_err(|_| "invalid saved remote REQ route")?;
            if installed.key()? != key {
                return Err("invalid saved remote REQ route key".into());
            }
            Ok(Row { installed, raw })
        })
        .collect()
}

impl Row {
    fn save(&mut self, conn: &Connection) -> Result<(), String> {
        let next = serde_json::to_string(&self.installed).map_err(|e| e.to_string())?;
        if next == self.raw {
            return Ok(());
        }
        let (key, before) = (self.installed.key()?, &self.raw);
        let changed = conn
            .execute(
                "UPDATE settings SET value = ?1 WHERE key = ?2 AND value = ?3",
                rusqlite::params![next, key, before],
            )
            .map_err(db_error)?;
        if changed != 1 {
            return Err("remote REQ settings changed; retry the pass".into());
        }
        self.raw = next;
        Ok(())
    }

    fn require_current(&self, conn: &Connection) -> Result<(), String> {
        let current: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM settings WHERE key=?1 AND value=?2)",
                rusqlite::params![self.installed.key()?, self.raw],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if current {
            Ok(())
        } else {
            Err("remote REQ settings changed; retry the pass".into())
        }
    }

    fn verify_checkout(&self, conn: &Connection, root: &std::path::Path) -> Result<(), String> {
        self.require_current(conn)?;
        verify_checkout_row(conn, &self.installed, root)
    }
}

fn verify_checkout_row(
    conn: &Connection,
    r: &Installed,
    root: &std::path::Path,
) -> Result<(), String> {
    let repo_id = if r.parent {
        r.link.server_id
    } else {
        r.link.microservice_id
    };
    let current: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM repositories WHERE id=?1 AND project_id=?2
               AND role='server' AND local_path=?3 AND github_name=?4 COLLATE NOCASE
               AND github_id IS ?5)",
            rusqlite::params![r.local_id, r.project_id, root.to_str(), r.local(), repo_id],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if current {
        Ok(())
    } else {
        Err("remote REQ writer checkout registration changed; retry".into())
    }
}

fn row_with(conn: &Connection, key: &str) -> Result<Option<Row>, String> {
    let raw = conn
        .query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .map_err(db_error)?;
    raw.map(|raw| {
        let installed: Installed =
            serde_json::from_str(&raw).map_err(|_| "invalid saved remote REQ route")?;
        if installed.key()? != key {
            return Err("invalid saved remote REQ route key".into());
        }
        Ok(Row { installed, raw })
    })
    .transpose()
}

fn db_error(e: rusqlite::Error) -> String {
    e.to_string()
}

/// Ownership is an exact ordered slug pair plus the local DB registration.
/// Check even if evidence expired, the peer disappeared, or consent was revoked.
pub(crate) fn assigned(db: &AppDb, sender: &Repository, recipient: &Repository) -> bool {
    let (Some(a), Some(b)) = (&sender.github_name, &recipient.github_name) else {
        return false;
    };
    let scoped = |row: &Row| {
        let r = &row.installed;
        let matches = |repo: &Repository, name: &str, slug: &str, id: Option<i64>| {
            slug.eq_ignore_ascii_case(name) || id.is_some_and(|id| repo.github_id == Some(id))
        };
        let server = |repo, name| matches(repo, name, &r.link.server, r.link.server_id);
        let ms = |repo, name| matches(repo, name, &r.link.microservice, r.link.microservice_id);
        let forward = server(sender, a) && ms(recipient, b);
        let reverse = server(recipient, b) && ms(sender, a);
        (forward || reverse) && (r.local_id == sender.id || r.local_id == recipient.id)
    };
    // On a malformed row, use the route keys to fail closed only for its pair.
    rows(db).map(|r| r.iter().any(scoped)).unwrap_or_else(|_| {
        [(a, b), (b, a)].into_iter().any(|(a, b)| {
            let route = Route {
                sender: a.to_ascii_lowercase(),
                recipient: b.to_ascii_lowercase(),
            };
            route.key().is_ok_and(|key| {
                [sender.id, recipient.id].into_iter().any(|id| {
                    db.get_setting(&format!("{PREFIX}{id}.{key}"))
                        .map_or(true, |s| s.is_some())
                })
            })
        })
    })
}

#[derive(Default)]
pub(crate) struct Runtime(
    Mutex<BTreeMap<String, Probe>>,
    Continuity,
    Mutex<BTreeMap<String, u8>>,
);

#[derive(Clone, Eq, PartialEq)]
struct Credentials {
    epoch: String,
    login: String,
}

impl Credentials {
    fn ready(&self) -> bool {
        !self.login.is_empty() && (self.epoch.is_empty() || self.epoch.starts_with("ready:"))
    }
}

fn credentials(conn: &Connection) -> Result<Credentials, String> {
    let get = |key: &str| -> Result<String, String> {
        conn.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()
        .map(|v: Option<String>| v.unwrap_or_default())
        .map_err(db_error)
    };
    Ok(Credentials {
        epoch: get(CREDENTIAL_KEY)?,
        login: get("github_login")?.trim().to_ascii_lowercase(),
    })
}

pub(crate) fn rule_proposal_account(db: &AppDb) -> Option<(String, String)> {
    let conn = db.conn.lock().ok()?;
    rule_proposal_account_on(&conn)
}

pub(crate) fn rule_proposal_account_on(conn: &Connection) -> Option<(String, String)> {
    let current = credentials(conn).ok()?;
    current.ready().then_some((current.login, current.epoch))
}

#[derive(Clone)]
struct Ticket {
    credentials: Credentials,
    request_id: Uuid,
    issued: Instant,
}

struct Probe {
    anchor: Identity,
    req: EvidenceRequest,
    credentials: Credentials,
    issued: Instant,
    submitted: Option<(Instant, Evidence)>,
    review: Option<registration::Candidate>,
    /// The enrolled checkout of a participant lane. It has no installed row
    /// that could ask again, so the probe itself is renewed on expiry.
    participant: Option<i64>,
}

impl Probe {
    fn ticket(&self) -> Ticket {
        Ticket {
            credentials: self.credentials.clone(),
            request_id: self.req.request_id,
            issued: self.issued,
        }
    }
}

fn probe(
    link: &Link,
    project_id: i64,
    local: &str,
    credentials: &Credentials,
    revocation_only: bool,
) -> Probe {
    // A revoked route needs exactly the writer fact: the peer endpoint may
    // be gone precisely when revocation runs, and waiting for every other
    // repository lookup would starve the withdrawal inside the freshness
    // window. Active delivery still requires the full link evidence.
    let repos = if revocation_only {
        link.repos()
            .into_iter()
            .filter(|r| r.full_name.eq_ignore_ascii_case(local))
            .collect()
    } else {
        link.repos()
    };
    Probe {
        anchor: link.anchor.clone(),
        req: EvidenceRequest {
            request_id: Uuid::new_v4(),
            account: credentials.login.clone(),
            project_id,
            destination: local.into(),
            repos,
            private_anchor_review: None,
        },
        credentials: credentials.clone(),
        issued: Instant::now(),
        submitted: None,
        review: None,
        participant: None,
    }
}

/// Forget probes of older credentials and expired ones. A participant lane is
/// asked about again instead: evidence lives shorter than the interval between
/// two automatic passes, so a pass alone would never find it fresh.
fn expire(pending: &mut BTreeMap<String, Probe>, conn: &Connection, auth: &Credentials) {
    pending.retain(|_, p| {
        if p.credentials != *auth {
            return false;
        }
        if p.issued.elapsed() < FRESH {
            return true;
        }
        let enrolled = p
            .participant
            .is_some_and(|id| shared_lane::still_enrolled(conn, id, &p.req).unwrap_or(false));
        if enrolled {
            p.req.request_id = Uuid::new_v4();
            p.issued = Instant::now();
            p.submitted = None;
        }
        enrolled
    });
}

pub(super) fn requests(db: &AppDb) -> Vec<EvidenceRequest> {
    let mut pending = db.remote_req.0.lock().unwrap();
    let conn = db.conn.lock().unwrap();
    let Ok(auth) = credentials(&conn) else {
        return Vec::new();
    };
    if !auth.ready() {
        return Vec::new();
    }
    expire(&mut pending, &conn, &auth);
    if let Ok(rows) = rows_with(&conn) {
        for row in rows {
            let r = row.installed;
            if r.login == auth.login && !(r.revoked && r.revocation_complete()) {
                if let Ok(key) = r.key() {
                    pending.entry(key).or_insert_with(|| {
                        probe(&r.link, r.project_id, r.local(), &auth, r.revoked)
                    });
                }
            }
        }
    }
    pending
        .values()
        .filter(|p| p.submitted.is_none())
        .map(|p| p.req.clone())
        .collect()
}

pub(super) fn submit(db: &AppDb, id: Uuid, facts: &Evidence) -> bool {
    let mut pending = db.remote_req.0.lock().unwrap();
    let conn = db.conn.lock().unwrap();
    let Ok(auth) = credentials(&conn) else {
        return false;
    };
    if !auth.ready() {
        return false;
    }
    let Some(p) = pending
        .values_mut()
        .find(|p| p.req.request_id == id && p.credentials == auth)
    else {
        return false;
    };
    if p.issued.elapsed() >= FRESH || p.submitted.is_some() {
        return false;
    }
    p.submitted = Some((Instant::now(), facts.clone()));
    true
}

fn current_facts(db: &AppDb, row: &Row) -> Result<(Ticket, Evidence), String> {
    let installed = &row.installed;
    let key = installed.key()?;
    let mut pending = db.remote_req.0.lock().unwrap();
    let conn = db.conn.lock().unwrap();
    row.require_current(&conn)?;
    let auth = credentials(&conn)?;
    if !auth.ready() || auth.login != installed.login {
        return Err(
            "awaiting current authenticated GitHub credentials for the remote REQ writer".into(),
        );
    }
    let make = || {
        probe(
            &installed.link,
            installed.project_id,
            installed.local(),
            &auth,
            installed.revoked,
        )
    };
    let p = pending.entry(key).or_insert_with(make);
    if p.credentials != auth
        || p.issued.elapsed() >= FRESH
        || p.submitted.as_ref().is_some_and(|(at, facts)| {
            at.elapsed() >= RETRY
                && if installed.revoked {
                    // A revoked route must not re-probe away partial evidence:
                    // the peer repo may be gone exactly when revocation runs.
                    !registration::revocation_facts_valid(
                        &installed.link,
                        installed.local(),
                        &installed.login,
                        facts,
                    )
                } else {
                    registration::check_facts(
                        &installed.link,
                        installed.local(),
                        &installed.login,
                        facts,
                    )
                    .is_err()
                }
        })
    {
        *p = make();
    }
    p.submitted
        .as_ref()
        .map(|(_, facts)| (p.ticket(), facts.clone()))
        .ok_or_else(|| "awaiting fresh authenticated GitHub repository evidence".into())
}

/// The shared lock order is runtime -> DB. The transaction also fences a
/// change from another DB connection. Callers do no network I/O in `effect`;
/// for push it only spawns the already prepared command, not waits for it.
fn with_authority<T>(
    db: &AppDb,
    auth: &Credentials,
    probe: Option<(&str, &Ticket)>,
    commit: bool,
    effect: impl FnOnce(&Connection, &mut BTreeMap<String, Probe>) -> Result<T, String>,
) -> Result<T, String> {
    let mut runtime = db.remote_req.0.lock().unwrap();
    let mut conn = db.conn.lock().unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    if credentials(&tx)? != *auth {
        return Err("remote REQ credential generation changed; retry with fresh evidence".into());
    }
    if let Some((key, ticket)) = probe {
        if !auth.ready()
            || ticket.credentials != *auth
            || !runtime.get(key).is_some_and(|p| {
                p.credentials == *auth
                    && p.req.request_id == ticket.request_id
                    && p.issued == ticket.issued
                    && p.issued.elapsed() < FRESH
                    && p.submitted.is_some()
            })
        {
            return Err("authenticated remote REQ evidence expired or was revoked; retry".into());
        }
    }
    let result = effect(&tx, &mut runtime)?;
    if commit {
        tx.commit().map_err(db_error)?;
    }
    Ok(result)
}

fn with_route<T>(
    db: &AppDb,
    row: &Row,
    ticket: &Ticket,
    root: &std::path::Path,
    effect: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    with_authority(
        db,
        &ticket.credentials,
        Some((&row.installed.key()?, ticket)),
        false,
        |conn, _| {
            row.verify_checkout(conn, root)?;
            effect()
        },
    )
}

fn save_authorized(
    db: &AppDb,
    row: &mut Row,
    auth: &Credentials,
    ticket: Option<&Ticket>,
    checkout: Option<&std::path::Path>,
) -> Result<(), String> {
    let key = row.installed.key()?;
    with_authority(
        db,
        auth,
        ticket.map(|ticket| (key.as_str(), ticket)),
        true,
        |conn, _| {
            if let Some(checkout) = checkout {
                row.verify_checkout(conn, checkout)?;
            } else {
                row.require_current(conn)?;
            }
            row.save(conn)
        },
    )
}

#[cfg(test)]
mod tests;
