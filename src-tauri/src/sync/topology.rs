//! F-000046: owner project graph, independent of enrollment and REQ delivery.
//! A wire pointer is only a locator. A verified graph requires the committed
//! owner structure and payload from the *same* canonical anchor commit.
use super::shared_structure as ss;
use crate::{db::AppDb, git_ops::GitBinary, git_sync, models::Repository};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::{Arc, Mutex, OnceLock, Weak},
};
use uuid::Uuid;

// Transport and product registration have distinct trust boundaries.
pub(crate) mod exchange;
mod privacy;
pub(crate) mod remote_req;
pub(crate) use privacy::is_consent_setting;
pub(crate) use privacy::{Evidence, EvidenceRequest, Privacy, PublicationStatus};
use privacy::{RepoIdentity, Scope};

pub const PATH: &str = ".sdh/topology.json";
pub(super) const ANCHOR_FETCH_FAILED: &str = "cannot fetch topology anchor: ";
pub(super) const SOURCE_ADVANCED: &str = "the owner ref advanced during topology verification";
const FORMAT: u32 = 1;
const MAX_BYTES: u64 = 256 * 1024;
// Serializes attempt settlement across two local clones of the same project.
// Callers hold their existing per-repo guard first; this module never takes it.
fn attempt(key: String) -> Arc<Mutex<()>> {
    static ATTEMPTS: OnceLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = OnceLock::new();
    let mut attempts = ATTEMPTS.get_or_init(Mutex::default).lock().unwrap();
    attempts.retain(|_, attempt| attempt.strong_count() != 0);
    if let Some(attempt) = attempts.get(&key).and_then(Weak::upgrade) {
        return attempt;
    }
    let attempt = Arc::new(Mutex::new(()));
    attempts.insert(key, Arc::downgrade(&attempt));
    attempt
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pointer {
    pub format: u32,
    pub project_uuid: Uuid,
    pub anchor: String,
    pub dev_ref: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub owner: String,
    pub pointer: Pointer,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub github: String,
    pub role: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub server: String,
    pub microservice_server: String,
    pub name: String,
}

/// Each endpoint writes only its own repository. These are proposed writer
/// identities; this type is deliberately not evidence of a writer's grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub sender: String,
    pub recipient: String,
}

impl Route {
    pub fn key(&self) -> Result<String, String> {
        require_slug(&self.sender)?;
        require_slug(&self.recipient)?;
        if self.sender == self.recipient {
            return Err("a topology route cannot point to itself".into());
        }
        Ok(format!(
            "{:x}",
            Sha256::digest([self.sender.as_bytes(), b"\0", self.recipient.as_bytes()].concat())
        ))
    }
}

/// Both owner refs must commit the exact same transition. Merely putting an
/// old owner/UUID on a new repo does not confer its authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handover {
    pub from: Identity,
    pub to: Identity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    pub format: u32,
    pub project_uuid: Uuid,
    pub name: String,
    pub project_type: String,
    pub parts: Vec<Part>,
    pub connections: Vec<Connection>,
    pub routes: Vec<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover: Option<Handover>,
}

#[derive(Clone, Debug)]
pub struct VerifiedAnchor {
    pub identity: Identity,
    pub revision: String,
    pub payload: Payload,
}

#[cfg(test)]
#[derive(Clone, Debug, Serialize)]
pub struct ProjectionView {
    pub identity: Identity,
    pub anchor_revision: String,
    pub source_revision: String,
    pub unavailable_reason: Option<String>,
    pub source_repo: String,
    pub source_role: Option<String>,
    pub display_name: String,
    pub parts: Vec<Part>,
    pub microservices: Vec<Connection>,
}

fn require_slug(slug: &str) -> Result<(), String> {
    if ss::is_valid_repo_full_name(slug) && slug == slug.to_ascii_lowercase() {
        Ok(())
    } else {
        Err("topology requires a normalized GitHub owner/repo".into())
    }
}

fn validate_identity(identity: &Identity) -> Result<(), String> {
    let p = &identity.pointer;
    require_slug(&p.anchor)?;
    if p.format != FORMAT
        || p.project_uuid.is_nil()
        || !ss::is_valid_branch_name(&p.dev_ref)
        || !ss::is_valid_login(&identity.owner)
        || identity.owner != identity.owner.to_ascii_lowercase()
    {
        return Err("invalid topology project identity or owner ref".into());
    }
    Ok(())
}

fn part_list(s: &ss::ProjectStructure) -> Vec<Part> {
    let mut parts = s
        .repos
        .iter()
        .map(|r| Part {
            github: r.github.to_ascii_lowercase(),
            role: r.role.clone(),
        })
        .collect::<Vec<_>>();
    parts.sort_by(|a, b| a.github.cmp(&b.github));
    parts
}

fn routes(parts: &[Part], connections: &[Connection]) -> Result<Vec<Route>, String> {
    let servers = parts
        .iter()
        .filter(|p| p.role == "server")
        .collect::<Vec<_>>();
    let mut pairs = BTreeSet::new();
    // Multiple claimed servers cannot offer a topology: do not pick one
    // arbitrarily, even just for display.
    if servers.len() > 1 {
        return Err("a topology may contain only one project server".into());
    }
    if let Some(server) = servers.first() {
        for client in parts
            .iter()
            .filter(|p| matches!(p.role.as_str(), "client" | "admin_client" | "test_client"))
        {
            pairs.insert((client.github.clone(), server.github.clone()));
        }
    }
    for edge in connections {
        require_slug(&edge.microservice_server)?;
        if servers.first().map(|p| &p.github) != Some(&edge.server)
            || parts.iter().any(|p| p.github == edge.microservice_server)
            || !ss::is_valid_free_text(&edge.name)
            || !pairs.insert((edge.server.clone(), edge.microservice_server.clone()))
        {
            return Err("invalid or duplicate topology microservice edge".into());
        }
    }
    let routes: Vec<_> = pairs
        .into_iter()
        .flat_map(|(a, b)| {
            [
                Route {
                    sender: a.clone(),
                    recipient: b.clone(),
                },
                Route {
                    sender: b,
                    recipient: a,
                },
            ]
        })
        .collect();
    for route in &routes {
        route.key()?;
    }
    Ok(routes)
}

fn validate_payload(
    p: &Payload,
    identity: &Identity,
    s: &ss::ProjectStructure,
) -> Result<(), String> {
    ss::validate_center_parts(
        &p.project_type,
        &identity.pointer.anchor,
        p.parts
            .iter()
            .map(|part| (part.github.as_str(), part.role.as_str())),
        !p.connections.is_empty() || !p.routes.is_empty(),
    )?;
    if p.format != FORMAT
        || p.project_uuid != identity.pointer.project_uuid
        || !ss::is_valid_free_text(&p.name)
        || !ss::PROJECT_TYPES.contains(&p.project_type.as_str())
        || p.parts.len() > 200
        || p.parts.iter().any(|part| {
            require_slug(&part.github).is_err() || !ss::REPO_ROLES.contains(&part.role.as_str())
        })
        || p.parts
            .windows(2)
            .any(|pair| pair[0].github >= pair[1].github)
        || !p
            .parts
            .iter()
            .any(|part| part.github == identity.pointer.anchor)
        || !s
            .repos
            .iter()
            .any(|r| r.github.eq_ignore_ascii_case(&identity.pointer.anchor))
        || p.connections.len() > 200
        || p.routes != routes(&p.parts, &p.connections)?
    {
        return Err("topology does not match its committed owner structure".into());
    }
    if let Some(h) = &p.handover {
        validate_identity(&h.from)?;
        validate_identity(&h.to)?;
        if h.from == h.to
            || h.from.pointer.project_uuid != h.to.pointer.project_uuid
            || (&h.from != identity && &h.to != identity)
        {
            return Err("invalid topology handover".into());
        }
    }
    Ok(())
}

fn validate_anchor_pair(
    payload: &Payload,
    id: &Identity,
    committed: &ss::ProjectStructure,
) -> Result<(), String> {
    validate_payload(payload, id, committed)?;
    if payload.name != committed.project.name
        || payload.project_type != committed.project.project_type
        || payload.parts != part_list(committed)
    {
        return Err("the anchor topology and committed project parts disagree".into());
    }
    Ok(())
}

fn fetch_anchor(
    git: &GitBinary,
    identity: &Identity,
    admins: &ss::AdminVerified,
    url: &impl Fn(&str) -> String,
) -> Result<VerifiedAnchor, String> {
    validate_identity(identity)?;
    let p = &identity.pointer;
    if !ss::main_is_trusted(&p.anchor, &identity.owner, admins) {
        return Err("the anchor owner is not verified for its GitHub repository".into());
    }
    let bare = tempfile::tempdir().map_err(|_| "cannot open a bare structural cache")?;
    let revision = git_sync::fetch_structural_tip(git, bare.path(), &url(&p.anchor), &p.dev_ref)
        .map_err(|e| format!("{ANCHOR_FETCH_FAILED}{}/{}: {e}", p.anchor, p.dev_ref))?;
    let s = read_structure(git, bare.path(), &revision)?;
    ss::validate_structure(&s, &p.anchor, admins)?;
    if !ss::logins_equal(&s.main.login, &identity.owner)
        || s.main.dev_branch != p.dev_ref
        || s.topology.as_ref() != Some(p)
    {
        return Err("the canonical anchor ref does not acknowledge this project identity".into());
    }
    let payload = read_payload(git, bare.path(), &revision)?;
    validate_anchor_pair(&payload, identity, &s)?;
    Ok(VerifiedAnchor {
        identity: identity.clone(),
        revision,
        payload,
    })
}

fn verify_anchor_with(
    git: &GitBinary,
    identity: &Identity,
    admins: &ss::AdminVerified,
    url: &impl Fn(&str) -> String,
) -> Result<VerifiedAnchor, String> {
    let anchor = fetch_anchor(git, identity, admins, url)?;
    let Some(h) = &anchor.payload.handover else {
        return Ok(anchor);
    };
    let other = if &h.from == identity { &h.to } else { &h.from };
    let peer = fetch_anchor(git, other, admins, url)?;
    if peer.payload.handover.as_ref() != Some(h) {
        return Err("the handover is not acknowledged on both owner refs".into());
    }
    Ok(if &h.from == identity { peer } else { anchor })
}

/// Structural discovery for the next handoff (including a recipient with no
/// anchor clone). The expected owner must be independently bound by GitHub
/// owner/admin verification; no acknowledgement or permission is returned.
pub fn verify_anchor(
    db: &AppDb,
    git: &GitBinary,
    identity: &Identity,
) -> Result<VerifiedAnchor, String> {
    let scoped_git =
        git_sync::github::with_account(git, db, &db.github_login().unwrap_or_default());
    verify_anchor_with(
        &scoped_git,
        identity,
        &ss::AdminVerified::load(db),
        &structural_url,
    )
}

fn structural_url(slug: &str) -> String {
    #[cfg(test)]
    {
        return TEST_ORIGINS
            .with(|origins| origins.borrow().get(slug).cloned())
            .unwrap_or_else(|| "file:///sdh-topology-unconfigured-fixture".into());
    }
    #[cfg(not(test))]
    git_sync::github_clone_url(slug)
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_ORIGINS: std::cell::RefCell<HashMap<String, String>> = Default::default();
}

fn read_structure(git: &GitBinary, root: &Path, rev: &str) -> Result<ss::ProjectStructure, String> {
    let bytes = git_sync::show_file_capped(
        git,
        root,
        rev,
        ss::STRUCTURE_REL_PATH,
        ss::MAX_STRUCTURE_BYTES,
    )?
    .ok_or("the owner ref has no committed project structure")?;
    ss::parse_structure(&bytes)
}

fn read_payload(git: &GitBinary, root: &Path, rev: &str) -> Result<Payload, String> {
    let bytes = git_sync::show_file_capped(git, root, rev, PATH, MAX_BYTES)?
        .ok_or("the anchor has no committed topology")?;
    serde_json::from_slice(&bytes).map_err(|_| "the committed topology is malformed".into())
}

pub fn has_source(db: &AppDb, repo_id: i64) -> Result<bool, String> {
    Ok(db
        .topology_source_identity(repo_id)
        .map_err(db_err)?
        .is_some())
}

pub(crate) fn unavailable(db: &AppDb, repo_id: i64, reason: &str) -> Result<(), String> {
    db.mark_topology_unavailable(repo_id, reason)
        .map_err(db_err)
}

/// Project membership is never assigned by this observer. Even when a
/// contributor can write docs on dev, this function never offers a Git write.
pub(crate) fn observe(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    branch: &str,
    tip: &str,
    login: &str,
) -> Result<bool, String> {
    let cached = db.topology_source_identity(repo.id).map_err(db_err)?;
    let result = (|| {
        let github = repo
            .github_name
            .as_deref()
            .ok_or("repository has no GitHub identity")?;
        let s = read_structure(git, root, tip)?;
        let admins = ss::AdminVerified::load(db);
        ss::validate_structure(&s, github, &admins)?;
        if s.main.dev_branch != branch {
            return Err("the source structure was not read from its owner ref".into());
        }
        if db.github_login().as_deref() != Some(login)
            || db.get_shared_state(repo.id).map_err(db_err)?.shared_mode
            || ss::repo_owner_is(github, login)
            || ss::derive_role(Some(&s), Some(login)) != Some(ss::Role::Contributor)
        {
            return Err("the source no longer enrolls this contributor".into());
        }
        let Some(pointer) = s.topology else {
            return if cached.is_none() {
                Ok(false)
            } else {
                Err("the owner removed the topology pointer".into())
            };
        };
        let advertised = Identity {
            owner: s.main.login.to_ascii_lowercase(),
            pointer,
        };
        let guard = attempt(
            cached
                .as_ref()
                .unwrap_or(&advertised)
                .pointer
                .project_uuid
                .to_string(),
        );
        let _attempt = guard.lock().unwrap();
        // Divergent claims cannot repoint an existing source without a
        // transition obtained from the previously trusted ref.
        let anchor = if let Some(prior) = cached.as_ref().filter(|prior| *prior != &advertised) {
            let anchor = verify_anchor(db, git, prior)?;
            if anchor.identity != advertised
                && !anchor
                    .payload
                    .handover
                    .as_ref()
                    .is_some_and(|h| h.from == advertised && h.to == anchor.identity)
            {
                return Err("the source claims a different topology identity or anchor".into());
            }
            anchor
        } else {
            verify_anchor(db, git, &advertised)?
        };
        // A fresh graph from the same ref must not be combined with an older
        // roster: the intervening commit may have revoked this contributor.
        if anchor.identity.pointer.anchor.eq_ignore_ascii_case(github)
            && anchor.identity.pointer.dev_ref == branch
            && anchor.revision != tip
        {
            return Err(SOURCE_ADVANCED.into());
        }
        if !anchor
            .payload
            .parts
            .iter()
            .any(|part| part.github.eq_ignore_ascii_case(github))
        {
            return Err("the canonical anchor no longer lists the source repository".into());
        }
        if repo.project_id.is_none() {
            super::shared::verify_bound_origin(git, root, github)?;
        }
        let current = db.get_repository(repo.id).map_err(db_err)?;
        if current.github_name != repo.github_name
            || current.local_path != repo.local_path
            || db.github_login().as_deref() != Some(login)
            || db.get_shared_state(repo.id).map_err(db_err)?.shared_mode
            || ss::AdminVerified::load(db) != admins
            || git_sync::rev_parse(git, root, &format!("refs/remotes/origin/{branch}"))?.as_deref()
                != Some(tip)
        {
            return Err("the topology source changed during verification".into());
        }
        db.save_topology_projection(repo, login, tip, &anchor, &admins)
            .map_err(db_err)
    })();
    if let Err(reason) = &result {
        db.mark_topology_unavailable(repo.id, reason)
            .map_err(db_err)?;
    }
    result
}

fn db_err(e: rusqlite::Error) -> String {
    e.to_string()
}

/// Enrollment may preserve the graph already disclosed on *this* owner ref,
/// but only the privacy-checked topology publisher can expand it. With no
/// published enrollment, bootstrap with this repo's own identity only.
pub(super) fn enrollment_only(
    mut built: ss::ProjectStructure,
    committed: Option<ss::ProjectStructure>,
    github: &str,
) -> ss::ProjectStructure {
    if let Some(committed) = committed {
        built.topology = committed.topology;
        built.project = committed.project;
        built.microservices = committed.microservices;
        built.repos = committed
            .repos
            .into_iter()
            .map(|mut old| {
                if let Some(now) = built
                    .repos
                    .iter()
                    .find(|part| part.github.eq_ignore_ascii_case(&old.github))
                {
                    old.share_specs = now.share_specs;
                }
                old
            })
            .collect();
    } else {
        built.topology = None;
        built
            .repos
            .retain(|part| part.github.eq_ignore_ascii_case(github));
        built.microservices.clear();
    }
    built
}

fn owner_eligible(
    db: &AppDb,
    r: &Repository,
    login: &str,
    admins: &ss::AdminVerified,
) -> Option<(String, String)> {
    let github = r.github_name.as_deref()?.to_ascii_lowercase();
    require_slug(&github).ok()?;
    if !ss::can_enable_shared(&github, login, admins) {
        return None;
    }
    let state = db.get_shared_state(r.id).ok()?;
    if !state.shared_mode || state.shared_role.as_deref() != Some("main") {
        return None;
    }
    let branch = db.get_autocommit_branch(r.id).ok()??;
    let branch = branch.trim();
    ss::is_valid_branch_name(branch).then(|| (github, branch.to_owned()))
}

fn choose_anchor(
    db: &AppDb,
    project_id: i64,
    login: &str,
    admins: &ss::AdminVerified,
) -> Result<Option<(String, String)>, String> {
    Ok(db
        .list_repos_by_project(Some(project_id))
        .map_err(db_err)?
        .into_iter()
        .filter_map(|r| {
            // On first publication only, elect among registrations with an
            // actual checkout through which the owner can publish. A later
            // rebind does not alter a stored election.
            let root = Path::new(r.local_path.as_deref()?);
            if !crate::git_ops::is_git_repo(root) {
                return None;
            }
            let (github, branch) = owner_eligible(db, &r, login, admins)?;
            Some((r.role.as_deref() != Some("server"), github, branch))
        })
        .min()
        .map(|(_, github, branch)| (github, branch)))
}

fn build_payload(
    db: &AppDb,
    project_id: i64,
    structure: &ss::ProjectStructure,
    id: &Identity,
    handover: Option<Handover>,
) -> Result<Payload, String> {
    let parts = part_list(structure);
    let mut connections = Vec::new();
    // Codices use the same local relation table, but they are not consumers'
    // microservice servers and do not become topology REQ peers.
    for ms_id in db.list_project_microservices(project_id).map_err(db_err)? {
        let ms = db.get_project(ms_id).map_err(db_err)?;
        if ms.project_type != "microservice" {
            continue;
        }
        let server = parts
            .iter()
            .find(|p| p.role == "server")
            .ok_or("a connected microservice has no parent project server")?;
        let repo = db.server_repo_of_microservice(ms_id)?;
        let github = repo
            .github_name
            .as_deref()
            .ok_or("a connected microservice has no GitHub server repository")?
            .to_ascii_lowercase();
        connections.push(Connection {
            server: server.github.clone(),
            microservice_server: github,
            name: ms.name,
        });
    }
    connections.sort_by(|a, b| a.microservice_server.cmp(&b.microservice_server));
    let routes = routes(&parts, &connections)?;
    let payload = Payload {
        format: FORMAT,
        project_uuid: id.pointer.project_uuid,
        name: structure.project.name.clone(),
        project_type: structure.project.project_type.clone(),
        parts,
        connections,
        routes,
        handover,
    };
    validate_anchor_pair(&payload, id, structure)?;
    Ok(payload)
}

fn publication_scope(
    db: &AppDb,
    project_id: i64,
    identity: &Identity,
    destination: &str,
    branch: &str,
    graph: Payload,
) -> Result<Scope, String> {
    let mut names: BTreeSet<String> = graph.parts.iter().map(|p| p.github.clone()).collect();
    names.extend(
        graph
            .connections
            .iter()
            .map(|e| e.microservice_server.clone()),
    );
    names.insert(destination.to_owned());
    names.insert(identity.pointer.anchor.clone());
    if let Some(handover) = &graph.handover {
        names.insert(handover.from.pointer.anchor.clone());
        names.insert(handover.to.pointer.anchor.clone());
    }
    let known = db.list_all_repos().map_err(db_err)?;
    let repos = names
        .into_iter()
        .map(|full_name| {
            let mut ids = known
                .iter()
                .filter(|r| {
                    r.github_name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(&full_name))
                })
                .filter_map(|r| r.github_id);
            let github_id = ids.next();
            if ids.any(|id| Some(id) != github_id) {
                return Err("topology repository identity is ambiguous".into());
            }
            Ok(RepoIdentity {
                full_name,
                github_id,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Scope {
        identity: identity.clone(),
        project_id,
        destination: destination.to_owned(),
        branch: branch.to_owned(),
        exact_graph: graph,
        repos,
    })
}

pub(crate) fn evidence_requests(db: &AppDb) -> Vec<EvidenceRequest> {
    let mut requests = db
        .github_login()
        .map(|l| db.topology_privacy.requests(&l.to_ascii_lowercase()))
        .unwrap_or_default();
    requests.extend(remote_req::requests(db));
    requests
}

pub(crate) fn accept_evidence(db: &AppDb, request_id: Uuid, evidence: Evidence) -> bool {
    if !evidence.approve_private_anchor && remote_req::submit(db, request_id, &evidence) {
        return true;
    }
    db.github_login().is_some_and(|l| {
        db.topology_privacy
            .accept(db, &l.to_ascii_lowercase(), request_id, evidence)
    })
}

pub(crate) fn publication_status(
    db: &AppDb,
    repo_id: Option<i64>,
    project_id: Option<i64>,
) -> Option<PublicationStatus> {
    db.github_login().and_then(|l| {
        db.topology_privacy
            .status(repo_id, project_id, &l.to_ascii_lowercase())
    })
}

/// Build only from the current owner's DB and the pinned, committed enrollment.
/// `publish` is the shared adapter's checked detached writer; it never takes
/// arbitrary worktree contents or writes a different origin/ref.
pub(crate) fn maintain_owner(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    login: &str,
    branch: &str,
    tip: &str,
    publish: impl FnOnce(&[git_sync::FileChange]) -> Result<(), String>,
) -> Result<bool, String> {
    let current = db.get_repository(repo.id).map_err(db_err)?;
    if current.local_path != repo.local_path
        || current.github_name != repo.github_name
        || db.github_login().as_deref() != Some(login)
    {
        return Err("the owner repository binding changed".into());
    }
    let Some(project_id) = current.project_id else {
        return Ok(false);
    };
    let guard = attempt(format!("owner-project:{project_id}"));
    let _attempt = guard.lock().unwrap();
    let admins = ss::AdminVerified::load(db);
    let (github, configured_branch) = owner_eligible(db, &current, login, &admins)
        .ok_or("the installation is not the verified shared owner")?;
    if configured_branch != branch {
        return Err("the configured owner ref changed".into());
    }
    let committed = read_structure(git, root, tip)?;
    ss::validate_structure(&committed, &github, &admins)?;
    if committed.main.dev_branch != branch
        || ss::derive_role(Some(&committed), Some(login)) != Some(ss::Role::Main)
    {
        return Err("the fetched ref does not bind the current owner".into());
    }
    let owner = login.to_ascii_lowercase();
    let identity = match db.topology_owner_binding(project_id).map_err(db_err)? {
        Some(id) => id,
        None => {
            let pointer = if let Some(pointer) = committed.topology.as_ref() {
                // Reinstallation may recover from canonical committed state.
                // A sibling alone cannot pin a new installation's anchor.
                if pointer.anchor != github {
                    return Ok(false);
                }
                pointer.clone()
            } else {
                let Some((anchor, dev_ref)) = choose_anchor(db, project_id, login, &admins)? else {
                    return Ok(false);
                };
                if anchor != github {
                    return Ok(false);
                }
                Pointer {
                    format: FORMAT,
                    project_uuid: Uuid::new_v4(),
                    anchor,
                    dev_ref,
                }
            };
            let id = Identity {
                owner: owner.clone(),
                pointer,
            };
            validate_identity(&id)?;
            if id.pointer.dev_ref != branch {
                return Err("the committed anchor ref does not match the owner ref".into());
            }
            if committed.topology.is_some() {
                validate_anchor_pair(&read_payload(git, root, tip)?, &id, &committed)?;
            }
            db.pin_topology_owner(project_id, &id).map_err(db_err)?;
            id
        }
    };
    validate_identity(&identity)?;
    if identity.owner != owner
        || committed
            .topology
            .as_ref()
            .is_some_and(|p| p != &identity.pointer)
    {
        return Err("the local owner binding disagrees with the committed topology".into());
    }
    let is_anchor = github == identity.pointer.anchor;
    if is_anchor && branch != identity.pointer.dev_ref {
        return Err("the pinned anchor cannot move to a different owner ref".into());
    }
    // Losing the anchor's verified authority or enrollment is not a reason
    // to select another. Existing pointers remain available for diagnosis.
    if !db
        .list_repos_by_project(Some(project_id))
        .map_err(db_err)?
        .iter()
        .any(|r| {
            owner_eligible(db, r, login, &admins).as_ref()
                == Some(&(
                    identity.pointer.anchor.clone(),
                    identity.pointer.dev_ref.clone(),
                ))
        })
    {
        return Err("the pinned anchor's shared owner binding is unavailable".into());
    }
    let desired = ss::build_structure(db, repo.id, login, Some(&committed))?;
    if desired.project.project_type == crate::models::CENTER
        && committed.project.project_type != crate::models::CENTER
        && !super::shared::center_writers_ready(git, root, &committed)
    {
        return Ok(false);
    }
    let before = if is_anchor && git_sync::blob_sha_at(git, root, tip, PATH)?.is_some() {
        let payload = read_payload(git, root, tip)?;
        validate_payload(&payload, &identity, &committed)?;
        Some(payload)
    } else {
        None
    };
    let handover = before.as_ref().and_then(|p| p.handover.clone());
    if handover.as_ref().is_some_and(|h| h.from == identity) {
        return Err("the pinned anchor is the outgoing side of a committed handover".into());
    }
    let payload = build_payload(db, project_id, &desired, &identity, handover.clone())?;
    let mut built = if is_anchor {
        let mut built = desired;
        // Legacy links can be name-only, including projects the canonical
        // graph cannot identify by a checked repo. Do not introduce them
        // via the paired project.json write; topology.json owns new links.
        if built.project.project_type != crate::models::CENTER {
            built.microservices = committed.microservices.clone();
        }
        built
    } else {
        // A sibling carries a pointer, not a second graph. In particular
        // never copy new anchor parts or microservice labels onto its ref.
        enrollment_only(desired, Some(committed.clone()), &github)
    };
    built.topology = Some(identity.pointer.clone());
    let mut changes = Vec::new();
    let file = |path: &str, bytes: Vec<u8>| git_sync::FileChange {
        rel_path: path.into(),
        content: Some(git_sync::FileContent::Bytes(bytes)),
    };
    if built != committed {
        let body = ss::serialize_structure(&built).into_bytes();
        if body.len() as u64 > ss::MAX_STRUCTURE_BYTES {
            return Err("the owner structure exceeds its read limit".into());
        }
        changes.push(file(ss::STRUCTURE_REL_PATH, body));
    }
    if is_anchor {
        if before.as_ref() != Some(&payload) {
            let mut body = serde_json::to_vec_pretty(&payload).map_err(|e| e.to_string())?;
            body.push(b'\n');
            if body.len() as u64 > MAX_BYTES {
                return Err("the owner topology exceeds its read limit".into());
            }
            changes.push(file(PATH, body));
        }
    }
    if changes.is_empty() {
        db.topology_privacy.clear_repo(repo.id);
        return Ok(false);
    }
    if db.get_repository(repo.id).map_err(db_err)?.project_id != Some(project_id)
        || owner_eligible(db, &current, login, &ss::AdminVerified::load(db))
            != Some((github.clone(), branch.to_owned()))
    {
        return Err("the owner project, role or ref changed before publication".into());
    }
    let scope = publication_scope(db, project_id, &identity, &github, branch, payload)?;
    // Every refusal is an admission decision, never a failed write: nothing
    // is published, and the project exposes it through publication_status.
    let ready = |scope| match db.topology_privacy.check(repo.id, scope) {
        Ok(()) => true,
        Err(status) => {
            if status != PublicationStatus::Checking {
                eprintln!("[topology] {github}: not published: {status:?}");
            }
            false
        }
    };
    if !ready(scope.clone()) {
        return Ok(false);
    }
    if !is_anchor {
        let verified = verify_anchor(db, git, &identity)?;
        if verified.identity != identity || verified.payload != scope.exact_graph {
            // The anchor publishes first; its pointer waits for that graph.
            return Ok(false);
        }
    }
    // Rebuild the evidence scope after any structural fetch and just before
    // the checked write. Delayed evidence for a changed graph or repo ID
    // cannot authorize this plan.
    let latest = ss::build_structure(db, repo.id, login, Some(&committed))?;
    let latest = build_payload(db, project_id, &latest, &identity, handover)?;
    let latest = publication_scope(db, project_id, &identity, &github, branch, latest)?;
    if latest != scope || db.github_login().as_deref() != Some(login) {
        return Err("the topology publication scope changed before publication".into());
    }
    if !ready(latest) {
        return Ok(false);
    }
    publish(&changes)?;
    db.topology_privacy.clear_repo(repo.id);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::shared;
    use std::{fs, path::PathBuf};
    use tempfile::TempDir;

    fn git() -> GitBinary {
        GitBinary::new(PathBuf::from("git"))
    }

    fn g(dir: &Path, args: &[&str]) -> String {
        let out = git_sync::run_ok(&git(), dir, args).unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    struct Origin {
        work: TempDir,
        bare: TempDir,
        slug: String,
    }

    impl Origin {
        fn new(slug: &str) -> Self {
            let work = tempfile::tempdir().unwrap();
            let bare = tempfile::tempdir().unwrap();
            g(work.path(), &["init", "-b", "dev"]);
            g(work.path(), &["config", "user.name", "Fixture"]);
            g(
                work.path(),
                &["config", "user.email", "fixture@example.invalid"],
            );
            g(work.path(), &["config", "commit.gpgsign", "false"]);
            g(bare.path(), &["init", "--bare", "-b", "dev"]);
            let url = bare.path().to_string_lossy().into_owned();
            g(work.path(), &["remote", "add", "origin", &url]);
            TEST_ORIGINS.with(|origins| origins.borrow_mut().insert(slug.into(), url));
            Self {
                work,
                bare,
                slug: slug.into(),
            }
        }

        fn publish_fixture(&self, s: &ss::ProjectStructure, payload: Option<&Payload>) {
            let work = self.work.path();
            fs::create_dir_all(work.join(".sdh")).unwrap();
            fs::write(
                work.join(ss::STRUCTURE_REL_PATH),
                ss::serialize_structure(s),
            )
            .unwrap();
            if let Some(payload) = payload {
                fs::write(work.join(PATH), serde_json::to_vec(payload).unwrap()).unwrap();
            } else if work.join(PATH).exists() {
                fs::remove_file(work.join(PATH)).unwrap();
            }
            g(work, &["add", ".sdh"]);
            g(work, &["commit", "-m", "fixture owner structure"]);
            g(work, &["push", "origin", "HEAD:refs/heads/dev"]);
        }

        fn snapshot(&self) -> (String, ss::ProjectStructure) {
            let tip = g(self.bare.path(), &["rev-parse", "refs/heads/dev"]);
            let s = read_structure(&git(), self.bare.path(), &tip).unwrap();
            (tip, s)
        }

        fn bind(
            &self,
            db: &AppDb,
            pid: Option<i64>,
            role: Option<&str>,
            owner: bool,
        ) -> Repository {
            let row = db
                .force_insert_github_repo(&self.slug, None, None, None, None, None)
                .unwrap();
            // Maintenance uses a portfolio-wide repo-ID guard, including
            // when different tests exercise separate installation DBs.
            let id = db.bump_repo_id(row.id);
            db.set_repo_local_path(id, self.work.path().to_str())
                .unwrap();
            db.set_autocommit_branch(id, Some(if owner { "dev" } else { "helper" }))
                .unwrap();
            if owner {
                db.set_shared_mode(id, true).unwrap();
                db.set_shared_role(id, Some("main")).unwrap();
            }
            db.assign_repository(id, pid, role).unwrap()
        }

        fn bind_consumer(&self, db: &AppDb, pid: i64, role: &str) -> (Repository, TempDir) {
            let root = tempfile::tempdir().unwrap();
            g(root.path(), &["init", "-b", "helper"]);
            g(root.path(), &["config", "user.name", "Contributor"]);
            g(
                root.path(),
                &["config", "user.email", "contributor@example.invalid"],
            );
            g(root.path(), &["config", "commit.gpgsign", "false"]);
            g(
                root.path(),
                &[
                    "remote",
                    "add",
                    "origin",
                    self.bare.path().to_str().unwrap(),
                ],
            );
            g(root.path(), &["fetch", "origin", "dev"]);
            g(root.path(), &["checkout", "-B", "helper", "origin/dev"]);
            let row = self.bind(db, Some(pid), Some(role), false);
            (
                db.set_repo_local_path(row.id, root.path().to_str())
                    .unwrap(),
                root,
            )
        }
    }

    impl Drop for Origin {
        fn drop(&mut self) {
            TEST_ORIGINS.with(|origins| origins.borrow_mut().remove(&self.slug));
        }
    }

    fn local_db(login: &str) -> AppDb {
        let db = AppDb::new(":memory:".into()).unwrap();
        db.set_setting("github_login", login).unwrap();
        db
    }

    fn remote_ms(db: &AppDb, parent: i64, github: &str) -> i64 {
        let ms = db.create_project("Mail", None, "microservice").unwrap();
        let repo = db
            .force_insert_github_repo(github, None, None, None, None, None)
            .unwrap();
        db.assign_repository(repo.id, Some(ms.id), Some("server"))
            .unwrap();
        db.connect_microservice(parent, ms.id).unwrap();
        ms.id
    }

    fn fixture_project(db: &AppDb, anchor: &Origin, peer: Option<&Origin>, name: &str) -> i64 {
        let pid = db.create_project(name, None, "standard").unwrap().id;
        let main = anchor.bind(db, Some(pid), Some("server"), true);
        let peer = peer.map(|peer| (peer, peer.bind(db, Some(pid), Some("client"), true)));
        for (remote, repo) in [(anchor, &main)]
            .into_iter()
            .chain(peer.iter().map(|(o, r)| (*o, r)))
        {
            let mut s =
                ss::build_structure(db, repo.id, &db.github_login().unwrap(), None).unwrap();
            s.participants.push(ss::Participant {
                login: "helper".into(),
                branch: "helper".into(),
                band_start: 500_000,
            });
            remote.publish_fixture(&s, None);
        }
        pid
    }

    fn ordinary(db: &AppDb, project: i64) {
        shared::run_phase_a_with_chronology(db, &git(), project);
        // Older structural tests use isolated synthetic all-public origins.
        // Publication still requests and validates the same typed evidence.
        for _ in 0..2 {
            if !supply_public(db) {
                break;
            }
            shared::run_phase_a_with_chronology(db, &git(), project);
        }
    }

    fn supply_public(db: &AppDb) -> bool {
        supply_evidence(db, |_| "public")
    }

    fn supply_evidence(db: &AppDb, visibility: impl Fn(&str) -> &'static str) -> bool {
        let mut accepted = false;
        for request in evidence_requests(db) {
            let request = serde_json::to_value(request).unwrap();
            let id: Uuid = serde_json::from_value(request["request_id"].clone()).unwrap();
            let facts: Vec<_> = request["repos"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(n, repo)| {
                    serde_json::json!({
                        "full_name": repo["full_name"],
                        "github_id": repo["github_id"].as_i64().unwrap_or(n as i64 + 1),
                        "can_administer": true,
                        "visibility": visibility(repo["full_name"].as_str().unwrap()),
                    })
                })
                .collect();
            accepted |= accept_evidence(
                db,
                id,
                serde_json::from_value(serde_json::json!({
                    "account": { "login": request["account"], "id": 41 }, "repos": facts,
                }))
                .unwrap(),
            );
        }
        accepted
    }

    #[test]
    fn private_topology_waits_for_owner_without_a_sync_failure() {
        let db = local_db("owner");
        let anchor = Origin::new("owner/infra");
        let project = fixture_project(&db, &anchor, None, "Infra");
        remote_ms(&db, project, "owner/info");
        let before = anchor.snapshot();
        let git = git();
        shared::run_phase_a_with_chronology(&db, &git, project);
        assert!(!supply_evidence(&db, |_| "private"));
        let pass = shared::run_phase_a_with_chronology(&db, &git, project);
        let outcome = pass.finish(&db, Some(&git));
        assert_eq!(
            publication_status(&db, None, Some(project)),
            Some(PublicationStatus::ApprovalRequired)
        );
        assert_eq!(anchor.snapshot(), before);
        assert!(
            !outcome
                .issues
                .iter()
                .any(|i| i.target.as_deref() == Some(PATH)),
            "{:?}",
            outcome.issues
        );
    }

    /// T-000322: a private repo next to a private anchor may not carry the
    /// pointer. That is a decision, not a failed write.
    #[test]
    fn a_private_sibling_is_refused_without_a_sync_failure() {
        let db = local_db("owner");
        let anchor = Origin::new("owner/api");
        let peer = Origin::new("owner/web");
        let project = fixture_project(&db, &anchor, Some(&peer), "Private pair");
        let peer_id = db.get_repository_by_name(&peer.slug).unwrap().id;
        let before = (anchor.snapshot(), peer.snapshot());
        let git = git();
        shared::run_phase_a_with_chronology(&db, &git, project);
        supply_evidence(&db, |_| "private");
        let outcome =
            shared::run_phase_a_with_chronology(&db, &git, project).finish(&db, Some(&git));
        assert_eq!(
            publication_status(&db, Some(peer_id), None),
            Some(PublicationStatus::WiderAudience)
        );
        assert_eq!((anchor.snapshot(), peer.snapshot()), before);
        assert!(
            !outcome
                .issues
                .iter()
                .any(|i| i.target.as_deref() == Some(PATH)),
            "{:?}",
            outcome.issues
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn maintenance_never_publishes_unproved_graph_or_private_pointer_to_public_sibling() {
        let owner = local_db("owner");
        let anchor = Origin::new("owner/api");
        let peer = Origin::new("owner/web");
        let project = fixture_project(&owner, &anchor, Some(&peer), "Private project");
        let ms = Origin::new("owner/hidden");
        remote_ms(&owner, project, &ms.slug);
        let repo_id = |slug: &str| owner.get_repository_by_name(slug).unwrap().id;
        let tick = |slug: &str| shared::maintain_chronology(&owner, &git(), repo_id(slug));
        let stable = |o: &Origin| o.snapshot().1;
        let anchor_before = stable(&anchor);
        let peer_before = stable(&peer);
        for slug in [&anchor.slug, &peer.slug] {
            tick(slug);
            assert_eq!(
                publication_status(&owner, Some(repo_id(slug)), None),
                Some(PublicationStatus::Checking)
            );
        }
        assert_eq!(stable(&anchor), anchor_before);
        assert_eq!(stable(&peer), peer_before);
        assert!(!supply_evidence(&owner, |slug| if slug == "owner/hidden" {
            "private"
        } else {
            "public"
        }));
        tick(&anchor.slug);
        tick(&peer.slug);
        assert_eq!(
            publication_status(&owner, None, Some(project)),
            Some(PublicationStatus::WiderAudience)
        );
        shared::run_phase_a_with_chronology(&owner, &git(), project);
        assert_eq!(stable(&anchor), anchor_before);
        assert_eq!(stable(&peer), peer_before);

        // Simulate a new authenticated observation. The private anchor can
        // publish its own identity and public parts without comparing ACLs.
        owner.topology_privacy.clear();
        tick(&anchor.slug);
        tick(&peer.slug);
        assert!(supply_evidence(&owner, |slug| if slug == "owner/api" {
            "private"
        } else {
            "public"
        }));
        tick(&anchor.slug);
        tick(&peer.slug);
        let (tip, after) = anchor.snapshot();
        assert!(after.topology.is_some());
        assert!(read_payload(&git(), anchor.bare.path(), &tip)
            .unwrap()
            .connections
            .iter()
            .any(|c| c.microservice_server == ms.slug));
        assert_eq!(stable(&peer), peer_before);
        assert_eq!(
            publication_status(&owner, Some(repo_id(&peer.slug)), None),
            Some(PublicationStatus::WiderAudience)
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn ordinary_sync_projects_uncloned_topology_and_owner_replaces_only_its_graph() {
        let server = Origin::new("owner/z-api");
        let client = Origin::new("owner/a-web");
        let same_name = Origin::new("elsewhere/z-api");
        let owner = local_db("owner");
        let project = fixture_project(&owner, &server, Some(&client), "Acme");
        let a = remote_ms(&owner, project, "alpha/mail");
        remote_ms(&owner, project, "beta/mail");
        // The publisher prefers an eligible shared server over a slug that
        // sorts before it, and runs through ordinary sync with no REQ lane.
        ordinary(&owner, project);
        ordinary(&owner, project);
        let identity = owner.topology_owner_binding(project).unwrap().unwrap();
        assert_eq!(identity.pointer.anchor, server.slug);
        assert_eq!(client.snapshot().1.topology, Some(identity.pointer.clone()));
        assert!(
            git_sync::blob_sha_at(&git(), client.bare.path(), &client.snapshot().0, PATH)
                .unwrap()
                .is_none()
        );
        let before = verify_anchor(&owner, &git(), &identity).unwrap();
        assert_eq!(before.payload.connections.len(), 2);
        assert!(before.payload.routes.contains(&Route {
            sender: "alpha/mail".into(),
            recipient: server.slug.clone()
        }));

        let cache = tempfile::tempdir().unwrap();
        let file = cache.path().join("local.db");
        let helper = AppDb::new(file.clone()).unwrap();
        helper.set_setting("github_login", "helper").unwrap();
        let local = helper.create_project("Acme", None, "standard").unwrap();
        let (web, _web_checkout) = client.bind_consumer(&helper, local.id, "other");
        // Independent install has no repository row or user checkout for
        // the parent server or either microservice.
        ordinary(&helper, local.id);
        let rows = helper.list_topology_views(Some(local.id), None).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].microservices.is_empty());
        let client_view = serde_json::to_value(&rows[0]).unwrap();
        let client_parts = client_view["parts"]
            .as_array()
            .expect("client view has project parts");
        assert_eq!(
            client_parts
                .iter()
                .filter(|part| part["role"] == "server")
                .collect::<Vec<_>>(),
            vec![&serde_json::json!({"github": server.slug, "role": "server"})]
        );
        assert!(client_view.get("routes").is_none());
        assert!(!client_view.to_string().contains("alpha/mail"));
        assert!(!client_view.to_string().contains("beta/mail"));
        assert_eq!(helper.list_all_repos().unwrap().len(), 1);
        assert_eq!(
            helper.get_repository(web.id).unwrap().role.as_deref(),
            Some("other")
        );
        assert_eq!(
            helper
                .get_shared_state(web.id)
                .unwrap()
                .shared_role
                .as_deref(),
            Some("contributor")
        );
        assert!(!helper.get_shared_state(web.id).unwrap().shared_mode);
        let (source_tip, _) = client.snapshot();
        assert!(maintain_owner(
            &helper,
            &git(),
            &web,
            _web_checkout.path(),
            "helper",
            "dev",
            &source_tip,
            |_| panic!("a contributor must not reach the publisher"),
        )
        .unwrap_err()
        .contains("not the verified shared owner"));

        let server_helper = local_db("helper");
        let server_project = server_helper
            .create_project("One server", None, "standard")
            .unwrap();
        let (server_source, _server_checkout) =
            server.bind_consumer(&server_helper, server_project.id, "server");
        ordinary(&server_helper, server_project.id);
        assert_eq!(server_helper.list_all_repos().unwrap().len(), 1);
        assert!(server_helper
            .list_project_microservices(server_project.id)
            .unwrap()
            .is_empty());
        let server_views = server_helper
            .list_topology_views(Some(server_project.id), None)
            .unwrap();
        assert_eq!(server_views.len(), 1);
        let server_view = serde_json::to_value(&server_views[0]).unwrap();
        assert!(server_view["parts"]
            .as_array()
            .expect("server view has project parts")
            .contains(&serde_json::json!({"github": client.slug, "role": "client"})));
        assert_eq!(server_views[0].microservices.len(), 2);
        assert_eq!(
            serde_json::to_value(
                &server_helper
                    .list_topology_views(None, Some(server_source.id))
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(&server_views).unwrap(),
        );

        let another_owner = local_db("elsewhere");
        let another = fixture_project(&another_owner, &same_name, None, "Acme");
        remote_ms(&another_owner, another, "beta/mail");
        let another_repo = another_owner
            .get_repository_by_name(&same_name.slug)
            .unwrap()
            .id;
        for _ in 0..30 {
            // Maintenance deliberately skips a busy policy guard. Rust runs
            // unrelated fixtures with separately allocated DB row IDs.
            shared::maintain_chronology(&another_owner, &git(), another_repo);
            if supply_public(&another_owner) {
                shared::maintain_chronology(&another_owner, &git(), another_repo);
            }
            if another_owner
                .topology_owner_binding(another)
                .unwrap()
                .is_some()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(
            same_name.snapshot().1.topology.is_some(),
            "{:?}",
            shared::maintenance_status(&another_owner, another_repo)
        );
        let (other, _other_checkout) = same_name.bind_consumer(&helper, local.id, "other");
        ordinary(&helper, local.id);
        let rows = helper.list_topology_views(Some(local.id), None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].identity, rows[1].identity);
        assert_eq!(rows[0].display_name, rows[1].display_name);
        assert_eq!(
            rows.iter()
                .find(|r| r.source_repo == same_name.slug)
                .unwrap()
                .microservices[0]
                .microservice_server,
            "beta/mail"
        );

        owner.update_project(project, "Renamed", None).unwrap();
        owner.disconnect_microservice(project, a).unwrap();
        let changed = owner.get_repository_by_name(&client.slug).unwrap();
        owner
            .assign_repository(changed.id, Some(project), Some("test_client"))
            .unwrap();
        ordinary(&owner, project);
        let current = verify_anchor(&owner, &git(), &identity).unwrap();
        assert_eq!(current.payload.name, "Renamed");
        assert_eq!(current.payload.connections.len(), 1);
        assert_eq!(
            current.payload.connections[0].microservice_server,
            "beta/mail"
        );
        ordinary(&helper, local.id);
        drop(helper);
        let helper = AppDb::new(file).unwrap();
        helper.mark_topology_stale_at_startup().unwrap();
        let stored = helper
            .list_topology_views(None, Some(web.id))
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(stored.identity, identity);
        assert_eq!(stored.display_name, "Renamed");
        assert_eq!(stored.source_role.as_deref(), Some("test_client"));
        assert!(stored.unavailable_reason.is_some());
        assert_eq!(
            helper.list_topology_views(None, Some(other.id)).unwrap()[0].display_name,
            "Acme"
        );
        assert!(helper
            .list_project_microservices(local.id)
            .unwrap()
            .is_empty());
        assert_eq!(helper.get_project(local.id).unwrap().name, "Acme");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn missing_anchor_retains_observation_and_does_not_trust_a_peer_copy() {
        let server = Origin::new("owner/api");
        let client = Origin::new("owner/web");
        let owner = local_db("owner");
        let project = fixture_project(&owner, &server, Some(&client), "Acme");
        ordinary(&owner, project);
        ordinary(&owner, project);
        let identity = owner.topology_owner_binding(project).unwrap().unwrap();
        let verified = verify_anchor(&owner, &git(), &identity).unwrap();
        let helper = local_db("helper");
        let local = helper.create_project("Local", None, "standard").unwrap();
        let (web, _checkout) = client.bind_consumer(&helper, local.id, "client");
        ordinary(&helper, local.id);
        assert!(helper.list_topology_views(None, Some(web.id)).unwrap()[0]
            .unavailable_reason
            .is_none());

        // Deliberately leave a stale committed copy on the non-anchor; the
        // canonical anchor is then withdrawn by a fixture owner commit.
        g(client.work.path(), &["pull", "--ff-only", "origin", "dev"]);
        client.publish_fixture(&client.snapshot().1, Some(&verified.payload));
        g(server.work.path(), &["pull", "--ff-only", "origin", "dev"]);
        let mut revoked = server.snapshot().1;
        revoked.topology = None;
        server.publish_fixture(&revoked, None);
        ordinary(&helper, local.id);
        let stale = &helper.list_topology_views(None, Some(web.id)).unwrap()[0];
        assert_eq!(stale.anchor_revision, verified.revision);
        assert!(stale.unavailable_reason.is_some());
        assert!(verify_anchor(&helper, &git(), &identity).is_err());
        let candidate = Identity {
            owner: "helper".into(),
            ..identity
        };
        assert!(verify_anchor(&helper, &git(), &candidate)
            .unwrap_err()
            .contains("not verified"));
    }

    #[test]
    fn handover_requires_both_committed_owner_refs_and_preserves_uuid() {
        let old = Origin::new("owner/old");
        let new = Origin::new("next/new");
        let former_owner = local_db("owner");
        let new_owner = local_db("next");
        let old_project = fixture_project(&former_owner, &old, None, "Before");
        let new_project = fixture_project(&new_owner, &new, None, "After");
        let uuid = Uuid::new_v4();
        let identity = |owner: &str, origin: &Origin| Identity {
            owner: owner.into(),
            pointer: Pointer {
                format: FORMAT,
                project_uuid: uuid,
                anchor: origin.slug.clone(),
                dev_ref: "dev".into(),
            },
        };
        let from = identity("owner", &old);
        let to = identity("next", &new);
        let mut old_structure = old.snapshot().1;
        let mut new_structure = new.snapshot().1;
        old_structure.topology = Some(from.pointer.clone());
        new_structure.topology = Some(to.pointer.clone());
        let h = Handover {
            from: from.clone(),
            to: to.clone(),
        };
        let target = build_payload(
            &new_owner,
            new_project,
            &new_structure,
            &to,
            Some(h.clone()),
        )
        .unwrap();
        let original =
            build_payload(&former_owner, old_project, &old_structure, &from, None).unwrap();
        new.publish_fixture(&new_structure, Some(&target));
        old.publish_fixture(&old_structure, Some(&original));
        assert!(verify_anchor(&former_owner, &git(), &to).is_err());
        assert_eq!(
            verify_anchor(&former_owner, &git(), &from)
                .unwrap()
                .identity,
            from
        );
        let transfer =
            build_payload(&former_owner, old_project, &old_structure, &from, Some(h)).unwrap();
        old.publish_fixture(&old_structure, Some(&transfer));
        let verified = verify_anchor(&former_owner, &git(), &from).unwrap();
        assert_eq!(verified.identity, to);
        assert_eq!(verified.payload.project_uuid, uuid);
        assert_eq!(verified.payload.name, "After");
    }

    #[test]
    fn route_hash_is_ordered_and_never_uses_a_repo_basename() {
        let route = Route {
            sender: "owner/web".into(),
            recipient: "owner/api".into(),
        };
        assert_eq!(
            route.key().unwrap(),
            "a6be449aa87e1f4ff0b3b9bcd6607ffb80df34466b28ce94b0901a37c41e4610"
        );
        assert_ne!(
            route.key(),
            Route {
                sender: route.recipient,
                recipient: route.sender.clone()
            }
            .key()
        );
        assert!(Route {
            sender: route.sender,
            recipient: "api".into()
        }
        .key()
        .is_err());
    }

    #[test]
    fn verified_parts_share_only_their_own_project_and_roll_back_failed_assignments() {
        let db = local_db("helper");
        let checkout = tempfile::tempdir().unwrap();
        let project_uuid = Uuid::new_v4();
        let mut graph = VerifiedAnchor {
            identity: Identity {
                owner: "owner".into(),
                pointer: Pointer {
                    format: FORMAT,
                    project_uuid,
                    anchor: "owner/api".into(),
                    dev_ref: "dev".into(),
                },
            },
            revision: "oid".into(),
            payload: Payload {
                format: FORMAT,
                project_uuid,
                name: "Shared".into(),
                project_type: "standard".into(),
                parts: vec![],
                connections: vec![],
                routes: vec![],
                handover: None,
            },
        };
        let mut repos = Vec::new();
        for (slug, role) in [("owner/api", "server"), ("owner/site", "client")] {
            graph.payload.parts.push(Part {
                github: slug.into(),
                role: role.into(),
            });
            let row = db
                .upsert_repository(slug, None, None, None, None, None)
                .unwrap();
            repos.push(
                db.set_repo_local_path(row.id, checkout.path().to_str())
                    .unwrap(),
            );
        }
        graph.payload.routes = routes(&graph.payload.parts, &[]).unwrap();
        let apply = |repo: &Repository| {
            db.save_topology_projection(
                repo,
                "helper",
                "oid",
                &graph,
                &ss::AdminVerified::default(),
            )
        };
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_assignment BEFORE UPDATE OF project_id ON repositories
             BEGIN SELECT RAISE(ABORT, 'fixture rollback'); END;",
            )
            .unwrap();
        assert!(apply(&repos[0]).is_err());
        assert!(db.list_projects().unwrap().is_empty());
        assert!(db.topology_source_identity(repos[0].id).unwrap().is_none());
        db.conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_assignment")
            .unwrap();
        std::thread::scope(|scope| {
            let a = scope.spawn(|| apply(&repos[0]));
            let b = scope.spawn(|| apply(&repos[1]));
            assert!(a.join().unwrap().unwrap());
            assert!(b.join().unwrap().unwrap());
        });
        let projects = db.list_projects().unwrap();
        assert_eq!(projects.len(), 1);
        for repo in repos {
            assert_eq!(
                db.get_repository(repo.id).unwrap().project_id,
                Some(projects[0].id)
            );
        }
    }

    #[test]
    fn verified_topology_recovers_an_enrolled_unassigned_repo() {
        let server = Origin::new("owner/info");
        let owner = local_db("owner");
        let project = fixture_project(&owner, &server, None, "Info");
        owner.update_project_type(project, "microservice").unwrap();
        let (_, mut structure) = server.snapshot();
        structure.project.project_type = "microservice".into();
        let uuid = Uuid::new_v4();
        structure.topology = Some(Pointer {
            format: FORMAT,
            project_uuid: uuid,
            anchor: server.slug.clone(),
            dev_ref: "dev".into(),
        });
        let payload = Payload {
            format: FORMAT,
            project_uuid: uuid,
            name: "Info".into(),
            project_type: "microservice".into(),
            parts: part_list(&structure),
            connections: vec![],
            routes: vec![],
            handover: None,
        };
        server.publish_fixture(&structure, Some(&payload));
        let storage = tempfile::tempdir().unwrap();
        let file = storage.path().join("helper.db");
        let helper = AppDb::new(file.clone()).unwrap();
        helper.set_setting("github_login", "helper").unwrap();
        let unrelated = helper.create_project("Info", None, "microservice").unwrap();
        let repo = server.bind(&helper, None, None, false);
        helper
            .set_shared_role(repo.id, Some("contributor"))
            .unwrap();
        ss::pin_after_accept(&helper, repo.id, &structure).unwrap();
        let root = server.work.path();
        let (tip, _) = server.snapshot();
        let observe_source =
            |db: &AppDb, repo: &Repository| observe(db, &git(), repo, root, "dev", &tip, "helper");
        helper.set_setting("github_login", "changed").unwrap();
        assert!(observe_source(&helper, &repo).is_err());
        helper.set_setting("github_login", "helper").unwrap();
        assert!(helper.get_repository(repo.id).unwrap().project_id.is_none());
        let check = |helper: &AppDb| {
            let current = helper.get_repository(repo.id).unwrap();
            observe_source(helper, &current).unwrap();
            helper.get_repository(repo.id).unwrap()
        };
        let recovered = check(&helper);
        assert!(helper.topology_source_identity(repo.id).unwrap().is_some());
        let id = recovered
            .project_id
            .expect("verified source needs a local project");
        assert_ne!(id, unrelated.id);
        assert_eq!(helper.get_project(id).unwrap().project_type, "microservice");
        assert!(!helper.get_project(id).unwrap().auto_sync_enabled);
        assert_eq!(recovered.role.as_deref(), Some("server"));
        helper.update_project(id, "My local name", None).unwrap();
        helper.assign_repository(repo.id, None, None).unwrap();
        drop(helper);
        let helper = AppDb::new(file).unwrap();
        helper.mark_topology_stale_at_startup().unwrap();
        let url = TEST_ORIGINS.with(|urls| urls.borrow_mut().remove(&server.slug).unwrap());
        assert!(observe_source(&helper, &repo).is_err());
        assert!(helper.get_repository(repo.id).unwrap().project_id.is_none());
        TEST_ORIGINS.with(|urls| urls.borrow_mut().insert(server.slug.clone(), url));
        assert_eq!(check(&helper).project_id, Some(id));
        assert_eq!(helper.get_project(id).unwrap().name, "My local name");
        helper
            .assign_repository(repo.id, Some(unrelated.id), Some("other"))
            .unwrap();
        let existing = check(&helper);
        assert_eq!(existing.project_id, Some(unrelated.id));
        assert_eq!(existing.role.as_deref(), Some("other"));
        assert_eq!(helper.list_projects().unwrap().len(), 2);

        // The anchor is the source itself. The second fetch can already see a
        // revocation while this checkout still has the previously enrolled tip.
        helper.assign_repository(repo.id, None, None).unwrap();
        structure.participants.clear();
        server.publish_fixture(&structure, Some(&payload));
        g(root, &["update-ref", "refs/remotes/origin/dev", &tip]);
        assert_eq!(observe_source(&helper, &repo).unwrap_err(), SOURCE_ADVANCED);
        let latest = server.snapshot().0;
        g(root, &["update-ref", "refs/remotes/origin/dev", &latest]);
        assert!(observe(&helper, &git(), &repo, root, "dev", &latest, "helper").is_err());
        assert!(helper.get_repository(repo.id).unwrap().project_id.is_none());
    }

    #[test]
    fn worktree_cannot_choose_between_two_committed_owner_branches() {
        let origin = Origin::new("owner/api");
        let owner = local_db("owner");
        let project = fixture_project(&owner, &origin, None, "Acme");
        ordinary(&owner, project);
        let (_, structure) = origin.snapshot();
        assert!(structure.topology.is_some());
        g(origin.work.path(), &["pull", "--ff-only", "origin", "dev"]);
        g(origin.work.path(), &["switch", "-c", "claim"]);
        let mut alternate = structure;
        alternate.main.dev_branch = "claim".into();
        fs::write(
            origin.work.path().join(ss::STRUCTURE_REL_PATH),
            ss::serialize_structure(&alternate),
        )
        .unwrap();
        g(origin.work.path(), &["add", ss::STRUCTURE_REL_PATH]);
        g(
            origin.work.path(),
            &["commit", "-m", "alternate owner claim"],
        );
        g(origin.work.path(), &["push", "origin", "claim"]);
        git_sync::fetch_shared_heads(&git(), origin.work.path()).unwrap();
        assert!(matches!(
            ss::discover_structure(&git(), origin.work.path(), &origin.slug, None, &ss::AdminVerified::default()).unwrap(),
            ss::DiscoverOutcome::Untrusted(reason) if reason.contains("ambiguous structure")
        ));
        assert!(matches!(
            ss::discover_structure(&git(), origin.work.path(), &origin.slug, Some("dev"), &ss::AdminVerified::default()).unwrap(),
            ss::DiscoverOutcome::Found(s, _) if s.main.dev_branch == "dev"
        ));
    }
}
