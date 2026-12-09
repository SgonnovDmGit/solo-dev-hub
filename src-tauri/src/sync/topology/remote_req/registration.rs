use super::*;
use crate::sync::topology::{
    exchange::{Audience, Discovery, EndpointEvidence, LocalWriter},
    require_slug, validate_identity, verify_anchor,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

const LINK_PREFIX: &str = "sdh-req:v1:";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Registration {
    pub project_id: i64,
    pub microservice_project_id: Option<i64>,
    pub link: Option<String>,
}

#[derive(Clone)]
pub(super) struct Candidate {
    pub(super) link: Link,
    project_id: i64,
    pub(super) local_id: i64,
    login: String,
    parent: bool,
    prior_generation: Option<Uuid>,
}

#[derive(Serialize)]
pub(crate) struct Review {
    pub request_id: Uuid,
    pub server: String,
    pub microservice: String,
    pub anchor: String,
    pub writer: String,
}

#[derive(Serialize)]
pub(crate) struct ReviewStatus {
    pub status: &'static str,
    pub writer_visibility: Option<&'static str>,
    pub public_scope_allowed: bool,
    pub detail: Option<String>,
}

fn slug(repo: &Repository) -> Result<String, String> {
    let name = repo
        .github_name
        .as_deref()
        .ok_or("writer requires a GitHub repository")?
        .to_ascii_lowercase();
    require_slug(&name)?;
    Ok(name)
}

fn normalize_link(link: Link) -> Result<Link, String> {
    validate_identity(&link.anchor)?;
    link.route(false).key()?;
    if link.version != 1
        || [link.server_id, link.microservice_id, link.anchor_id]
            .into_iter()
            .flatten()
            .any(|n| n <= 0)
    {
        return Err("invalid remote REQ project link".into());
    }
    for (slug, id) in [
        (&link.server, link.server_id),
        (&link.microservice, link.microservice_id),
    ] {
        if slug == &link.anchor.pointer.anchor
            && id.zip(link.anchor_id).is_some_and(|(a, b)| a != b)
        {
            return Err("project link has inconsistent anchor repository IDs".into());
        }
    }
    Ok(link)
}

fn parse(encoded: &str) -> Result<Link, String> {
    let encoded = encoded
        .trim()
        .strip_prefix(LINK_PREFIX)
        .filter(|s| s.len() <= 2048)
        .ok_or("expected an SDH remote REQ project link")?;
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| "invalid remote REQ project link")?;
    normalize_link(serde_json::from_slice(&bytes).map_err(|_| "invalid remote REQ project link")?)
}

fn encode(link: &Link) -> Result<String, String> {
    Ok(format!(
        "{LINK_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(link).map_err(|e| e.to_string())?)
    ))
}

pub(super) fn canonical(
    db: &AppDb,
    git: &GitBinary,
    link: &Link,
) -> Result<super::super::VerifiedAnchor, String> {
    let anchor = verify_anchor(db, git, &link.anchor)?;
    if anchor.identity != link.anchor
        || !anchor
            .payload
            .connections
            .iter()
            .any(|edge| edge.server == link.server && edge.microservice_server == link.microservice)
    {
        return Err("the canonical anchor no longer acknowledges the exact REQ connection".into());
    }
    Ok(anchor)
}

pub(crate) fn prepare(db: &AppDb, git: &GitBinary, input: Registration) -> Result<Review, String> {
    let repo = db.server_repo_of_microservice(input.project_id)?;
    let local = slug(&repo)?;
    let auth = credentials(&db.conn.lock().unwrap())?;
    if !auth.ready() {
        return Err("authenticate to verify the remote REQ writer".into());
    }
    let login = auth.login.clone();
    let (link, parent) = match (input.microservice_project_id, input.link) {
        (Some(peer), None) => {
            if !db
                .list_project_microservices(input.project_id)
                .map_err(db_error)?
                .contains(&peer)
            {
                return Err("microservice is not connected to this project".into());
            }
            let target = db.server_repo_of_microservice(peer)?;
            let anchor = db
                .topology_owner_binding(input.project_id)
                .map_err(db_error)?
                .ok_or("publish the canonical shared project topology before issuing its link")?;
            if anchor.owner != login {
                return Err("only the canonical project owner can issue this link".into());
            }
            let anchor_id = db
                .get_repository_by_name(&anchor.pointer.anchor)
                .ok()
                .and_then(|r| r.github_id);
            (
                normalize_link(Link {
                    version: 1,
                    anchor,
                    server: local.clone(),
                    microservice: slug(&target)?,
                    server_id: repo.github_id,
                    microservice_id: target.github_id,
                    anchor_id,
                })?,
                true,
            )
        }
        (None, Some(encoded)) => {
            if db
                .get_project(input.project_id)
                .map_err(db_error)?
                .project_type
                != "microservice"
            {
                return Err(
                    "open this project link against the microservice's canonical server checkout"
                        .into(),
                );
            }
            let link = parse(&encoded)?;
            if link.microservice != local {
                return Err("project link names a different microservice writer".into());
            }
            (link, false)
        }
        _ => return Err("select a connected microservice or enter one project link".into()),
    };
    canonical(db, git, &link)?;
    verify_checkout(git, &repo, &local)?;
    // The authenticated review may supply a new admin fact; independently
    // check the registered checkout and owner/admin when accepting it.
    let mut pending = db.remote_req.0.lock().unwrap();
    let conn = db.conn.lock().unwrap();
    if credentials(&conn)? != auth {
        return Err("GitHub credentials changed during remote REQ discovery; retry".into());
    }
    pending.retain(|_, p| p.credentials == auth && p.issued.elapsed() < FRESH);
    if pending.values().filter(|p| p.review.is_some()).count() >= 32 {
        return Err(
            "too many pending remote REQ reviews; retry when an earlier review expires".into(),
        );
    }
    let mut p = probe(&link, input.project_id, &local, &auth, false);
    let id = p.req.request_id;
    let prior_generation =
        row_with(&conn, &key(&link, repo.id)?)?.map(|row| row.installed.consent_generation);
    p.review = Some(Candidate {
        link: link.clone(),
        project_id: input.project_id,
        local_id: repo.id,
        login,
        parent,
        prior_generation,
    });
    pending.insert(format!("review:{id}"), p);
    Ok(Review {
        request_id: id,
        server: link.server,
        microservice: link.microservice,
        anchor: link.anchor.pointer.anchor,
        writer: local,
    })
}

fn verify_checkout(git: &GitBinary, repo: &Repository, slug: &str) -> Result<(), String> {
    let root = std::path::Path::new(
        repo.local_path
            .as_deref()
            .ok_or("local writer checkout is not registered")?,
    );
    let origin = crate::git_sync::origin_url_of_worktree_root(git, root)?;
    if crate::git_ops::remote_matches_github(&origin, slug) {
        Ok(())
    } else {
        Err("local writer checkout origin does not match the exact GitHub repository".into())
    }
}

pub(super) fn check_facts(
    link: &Link,
    local: &str,
    login: &str,
    evidence: &Evidence,
) -> Result<(i64, Audience, bool), String> {
    let account = verified_repos(link, login, evidence)?;
    let own = evidence
        .repos
        .iter()
        .find(|f| f.full_name.eq_ignore_ascii_case(local))
        .ok_or("missing GitHub evidence for the local writer")?;
    if !own.can_administer {
        return Err(
            "the current GitHub account lacks administration rights to its writer repository"
                .into(),
        );
    }
    let all_public = evidence
        .repos
        .iter()
        .all(|f| f.visibility == Visibility::Public);
    let audience = match own.visibility {
        Visibility::Private => Audience::Private,
        Visibility::Public if all_public => Audience::ApprovedPublic,
        _ => {
            return Err(
                "private topology or peer identity cannot be published to a public writer".into(),
            )
        }
    };
    Ok((account, audience, all_public))
}

pub(super) fn verified_repos(link: &Link, login: &str, evidence: &Evidence) -> Result<i64, String> {
    let account = evidence
        .account
        .as_ref()
        .filter(|a| a.id > 0 && a.login.eq_ignore_ascii_case(login))
        .ok_or("authenticated GitHub account is unavailable or changed")?;
    let expected = link.repos();
    let mut names = BTreeSet::new();
    let mut ids = BTreeSet::new();
    if expected.len() != evidence.repos.len()
        || evidence.repos.iter().any(|fact| {
            let name = fact.full_name.to_ascii_lowercase();
            fact.github_id <= 0
                || !names.insert(name.clone())
                || !ids.insert(fact.github_id)
                || !expected.iter().any(|expect| {
                    expect.full_name == name
                        && expect.github_id.is_none_or(|id| id == fact.github_id)
                })
                || !matches!(fact.visibility, Visibility::Private | Visibility::Public)
        })
    {
        return Err("missing GitHub read access, repository identity changed, or repo visibility is unverified".into());
    }
    Ok(account.id)
}

pub(super) fn audiences(facts: &Evidence) -> BTreeMap<String, Visibility> {
    facts
        .repos
        .iter()
        .map(|f| (f.full_name.to_ascii_lowercase(), f.visibility))
        .collect()
}

/// The wire attestation token: an opaque digest of the exact reviewed
/// visibility posture — anchor and both endpoint visibilities together —
/// that the route's consent was approved under. Both sides derive it from
/// the same canonical serialization, so equality means both operators
/// consented under the same topology posture; a hash disclosure on the
/// wire reveals nothing about the repositories themselves.
pub(crate) fn visibility_attestation(
    audiences: &BTreeMap<String, Visibility>,
) -> crate::sync::topology::exchange::Revision {
    let canonical = serde_json::to_vec(audiences).unwrap_or_default();
    crate::sync::topology::exchange::Revision::of(&canonical)
}

pub(crate) fn review_status(db: &AppDb, id: Uuid) -> Result<ReviewStatus, String> {
    let pending = db.remote_req.0.lock().unwrap();
    let auth = credentials(&db.conn.lock().unwrap())?;
    let p = pending
        .get(&format!("review:{id}"))
        .filter(|p| auth.ready() && p.credentials == auth && p.issued.elapsed() < FRESH)
        .ok_or("remote REQ review expired; prepare it again")?;
    let c = p.review.as_ref().ok_or("invalid remote REQ review")?;
    let Some((_, facts)) = &p.submitted else {
        return Ok(ReviewStatus {
            status: "checking",
            writer_visibility: None,
            public_scope_allowed: false,
            detail: None,
        });
    };
    Ok(
        match check_facts(&c.link, &p.req.destination, &c.login, facts) {
            Ok((_, audience, allowed)) => ReviewStatus {
                status: "ready",
                writer_visibility: Some(if audience == Audience::Private {
                    "private"
                } else {
                    "public"
                }),
                public_scope_allowed: allowed,
                detail: None,
            },
            Err(detail) => ReviewStatus {
                status: "blocked",
                writer_visibility: None,
                public_scope_allowed: false,
                detail: Some(detail),
            },
        },
    )
}

pub(super) fn endpoint_facts(
    link: &Link,
    facts: &Evidence,
    at: Instant,
) -> Result<EndpointEvidence, String> {
    let facts = Evidence {
        account: facts.account.clone(),
        repos: facts
            .repos
            .iter()
            .filter(|r| {
                r.full_name.eq_ignore_ascii_case(&link.server)
                    || r.full_name.eq_ignore_ascii_case(&link.microservice)
            })
            .cloned()
            .collect(),
        approve_private_anchor: false,
    };
    EndpointEvidence::from_authenticated(&facts, at).map_err(|e| e.to_string())
}

/// Facts-only validity of revocation evidence: the same account freshly
/// proves administration of exactly the route's writer. Everything else the
/// full consent check requires (peer endpoint, anchor, audience) may already
/// be gone precisely when revocation is needed.
pub(super) fn revocation_facts_valid(
    link: &Link,
    local: &str,
    login: &str,
    facts: &Evidence,
) -> bool {
    let Some(account) = facts.account.as_ref().filter(|a| a.id > 0) else {
        return false;
    };
    account.login.eq_ignore_ascii_case(login)
        && facts.repos.iter().any(|fact| {
            fact.full_name.eq_ignore_ascii_case(local)
                && fact.can_administer
                && fact.github_id > 0
                && link
                    .repos()
                    .iter()
                    .any(|identity| {
                        identity.full_name.eq_ignore_ascii_case(local)
                            && identity.github_id.is_none_or(|id| id == fact.github_id)
                    })
        })
}

/// Narrowly scoped revocation authorization: registration consistency plus
/// fresh verified administration of exactly the same writer and binding.
/// Never a delivery authorization; the peer endpoint and the canonical edge
/// are deliberately not re-proven here.
pub(super) fn revocation_writer(
    db: &AppDb,
    git: &GitBinary,
    route: &Installed,
    facts: &Evidence,
    observed_at: Instant,
) -> Result<(Repository, LocalWriter), String> {
    let repo = db.server_repo_of_microservice(route.project_id)?;
    if repo.id != route.local_id
        || !repo
            .github_name
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(route.local()))
        || !db
            .github_login()
            .is_some_and(|l| l.eq_ignore_ascii_case(&route.login))
    {
        return Err("local canonical writer registration or account changed".into());
    }
    if !revocation_facts_valid(&route.link, route.local(), &route.login, facts) {
        return Err(
            "revoking remote REQ consent requires fresh verified administration of the same writer"
                .into(),
        );
    }
    if facts.account.as_ref().map(|a| a.id) != Some(route.account_id) {
        return Err("authenticated GitHub account changed".into());
    }
    let writer = LocalWriter::verify_revocation(db, git, route.local_id, facts, observed_at)
        .map_err(|e| e.to_string())?;
    Ok((repo, writer))
}

pub(super) fn registration_ok(
    db: &AppDb,
    git: &GitBinary,
    project_id: i64,
    local_id: i64,
    slug: &str,
    login: &str,
    evidence: Option<&EndpointEvidence>,
) -> Result<(Repository, LocalWriter), String> {
    let repo = db.server_repo_of_microservice(project_id)?;
    if repo.id != local_id
        || !repo
            .github_name
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(slug))
        || !db
            .github_login()
            .is_some_and(|l| l.eq_ignore_ascii_case(login))
    {
        return Err("local canonical writer registration or account changed".into());
    }
    Ok((
        repo,
        match evidence {
            Some(evidence) => LocalWriter::verify_with_evidence(db, git, local_id, evidence),
            None => LocalWriter::verify(db, git, local_id),
        }
        .map_err(|e| e.to_string())?,
    ))
}

pub(crate) fn approve(
    db: &AppDb,
    git: &GitBinary,
    request_id: Uuid,
    public_metadata: bool,
) -> Result<Option<String>, String> {
    let request_key = format!("review:{request_id}");
    let (c, ticket, facts, destination) = {
        let pending = db.remote_req.0.lock().unwrap();
        let auth = credentials(&db.conn.lock().unwrap())?;
        let p = pending
            .get(&request_key)
            .filter(|p| auth.ready() && p.credentials == auth && p.issued.elapsed() < FRESH)
            .ok_or("remote REQ review expired; prepare it again")?;
        (
            p.review.clone().ok_or("invalid remote REQ review")?,
            p.ticket(),
            p.submitted
                .as_ref()
                .ok_or("awaiting fresh GitHub evidence")?
                .1
                .clone(),
            p.req.destination.clone(),
        )
    };
    let route_key = key(&c.link, c.local_id)?;
    let before = row_with(&db.conn.lock().unwrap(), &route_key)?;
    if before.as_ref().map(|row| row.installed.consent_generation) != c.prior_generation {
        return Err("remote REQ consent changed during review; prepare it again".into());
    }
    let expected_row = before.map(|r| r.raw);
    let (account_id, audience, _) = check_facts(&c.link, &destination, &c.login, &facts)?;
    if audience == Audience::ApprovedPublic && !public_metadata {
        return Err("explicit public identity disclosure is required".into());
    }
    let policy = crate::sync::shared::specs_policy_guard(c.local_id);
    let _policy = policy.lock().unwrap();
    let mut link = c.link.clone();
    let id = |slug: &str| {
        facts
            .repos
            .iter()
            .find(|r| r.full_name.eq_ignore_ascii_case(slug))
            .map(|r| r.github_id)
    };
    link.server_id = id(&link.server);
    link.microservice_id = id(&link.microservice);
    link.anchor_id = id(&link.anchor.pointer.anchor);
    let anchor = canonical(db, git, &link)?;
    let evidence = endpoint_facts(&link, &facts, ticket.issued)?;
    let (repo, writer) = registration_ok(
        db,
        git,
        c.project_id,
        c.local_id,
        &destination,
        &c.login,
        Some(&evidence),
    )?;
    if c.parent {
        if db
            .topology_owner_binding(c.project_id)
            .map_err(db_error)?
            .as_ref()
            != Some(&link.anchor)
            || !db
                .list_project_microservices(c.project_id)
                .map_err(db_error)?
                .into_iter()
                .any(|id| {
                    db.server_repo_of_microservice(id).is_ok_and(|peer| {
                        slug(&peer).as_deref() == Ok(link.microservice.as_str())
                            && peer
                                .github_id
                                .is_none_or(|id| Some(id) == link.microservice_id)
                    })
                })
        {
            return Err("owner's exact local project connection changed during review".into());
        }
    } else if db.get_project(c.project_id).map_err(db_error)?.project_type != "microservice" {
        return Err("local writer no longer belongs to a microservice project".into());
    }
    // Reserve the authoring directory so a confirmed route has a place to
    // queue work even if the peer is temporarily unavailable.
    let installed_dir = link.route(!c.parent).key()?;
    let mut approvals = Vec::new();
    for reverse in [false, true] {
        let discovery = Discovery::from_anchor(anchor.clone(), &link.route(reverse))
            .map_err(|e| e.to_string())?;
        let side = if c.parent != reverse {
            Side::Sender
        } else {
            Side::Recipient
        };
        approvals.push(
            Approval::approve_metadata(&discovery, &writer, &evidence, side, audience)
                .map_err(|e| e.to_string())?,
        );
    }
    let link_string = c.parent.then(|| encode(&link)).transpose()?;
    // Prepare and verify the local Git-only exclusion before making an
    // authoring directory/route visible. Do not perform Git I/O in the fence.
    let root = std::path::Path::new(
        repo.local_path
            .as_deref()
            .ok_or("local REQ writer checkout is absent")?,
    );
    let dir = root.join("docs/remote-req/outbox").join(installed_dir);
    if !db.get_shared_state(repo.id).map_err(db_error)?.shared_mode {
        super::sync_pass::prepare_source_lane(git, root, &destination, &dir)?;
    }
    with_authority(
        db,
        &ticket.credentials,
        Some((&request_key, &ticket)),
        true,
        |conn, pending| {
            let mut existing = rows_with(conn)?;
            if existing
                .iter()
                .find(|row| row.installed.key().as_deref() == Ok(route_key.as_str()))
                .map(|row| &row.raw)
                != expected_row.as_ref()
            {
                return Err("remote REQ settings changed during review; prepare it again".into());
            }
            if existing.iter().any(|row| {
                row.installed.local_id == c.local_id
                    && row.installed.link.server == link.microservice
                    && row.installed.link.microservice == link.server
            }) {
                return Err(
                    "the inverse connection already owns both ordered exchange lanes".into(),
                );
            }
            if let Some(row) = existing
                .iter_mut()
                .find(|r| r.installed.key().as_deref() == Ok(route_key.as_str()))
            {
                if row.installed.link != link
                    || row.installed.account_id != account_id
                    || row.installed.login != c.login
                {
                    return Err("a different exact binding already owns this endpoint pair".into());
                }
                if row.installed.revoked {
                    // A revoked route must finish publishing the revoke under the
                    // previous consent before new consent can activate it. The
                    // predicate is the same completion bookkeeping the pass
                    // uses, never the display status: a legacy row persisted
                    // before completion tracking must reconcile first.
                    if !row.installed.revocation_complete() {
                        return Err(
                            "finish the queued remote REQ revocation before renewing consent"
                                .into(),
                        );
                    }
                    row.installed.approvals =
                        approvals.try_into().map_err(|_| "missing REQ approval")?;
                    row.installed.revoked = false;
                    row.installed.consent_generation = Uuid::new_v4();
                    row.installed.renewed_private = audience == Audience::Private;
                    row.installed.public_documents = Default::default();
                    row.installed.revocation_source_done = [false, false];
                    row.installed.revocation_exchange_done = [false, false];
                    row.installed.audiences = audiences(&facts);
                } else if row
                    .installed
                    .approvals
                    .iter()
                    .any(|a| a.audience() != audience)
                    || row.installed.audiences != audiences(&facts)
                {
                    return Err("writer visibility changed; revoke the old route consent before approving a new audience".into());
                }
                row.installed.status = "queued".into();
                row.verify_checkout(conn, root)?;
                row.save(conn)?;
            } else {
                let installed = Installed {
                    link: link.clone(),
                    project_id: c.project_id,
                    local_id: c.local_id,
                    account_id,
                    login: c.login.clone(),
                    parent: c.parent,
                    audiences: audiences(&facts),
                    approvals: approvals.try_into().map_err(|_| "missing REQ approval")?,
                    consent_generation: Uuid::new_v4(),
                    withdrawn_generation: None,
                    renewed_private: false,
                    revoked: false,
                    status: "queued".into(),
                    revocation_source_done: [false, false],
                    revocation_exchange_done: [false, false],
                    refs: Default::default(),
                    public_documents: Default::default(),
                    documents: Default::default(),
                };
                let raw = serde_json::to_string(&installed).map_err(|e| e.to_string())?;
                verify_checkout_row(conn, &installed, root)?;
                conn.execute(
                    "INSERT INTO settings(key,value) VALUES (?1,?2)",
                    rusqlite::params![route_key, raw],
                )
                .map_err(db_error)?;
            }
            let mut fact_probe = probe(&link, c.project_id, &destination, &ticket.credentials, false);
            fact_probe.issued = ticket.issued;
            fact_probe.submitted = Some((Instant::now(), facts));
            pending.insert(route_key, fact_probe);
            pending.remove(&request_key);
            Ok(link_string)
        },
    )
}
