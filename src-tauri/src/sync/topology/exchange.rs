//! F-000046 remote-only REQ lane. Discovery, local approval, Git credentials
//! and the peer's acknowledgement are separate prerequisites, not substitutes.
//! Callers own the durable approval/intent store and the exact local lane files.

use super::{
    privacy::{RepoFact, Visibility},
    require_slug, ss, validate_identity, verify_anchor, Evidence, Identity, Route, VerifiedAnchor,
};
use crate::{db::AppDb, git_ops, git_ops::GitBinary, git_sync};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt, path::Path, time::Instant};

mod storage;
mod wire;
pub(crate) use storage::{Continuity, ExchangeStorage, Session};

pub const BRANCH: &str = "sdh/req-exchange";
const REF: &str = "refs/heads/sdh/req-exchange";
// Production freshness bounds how long one interactive verification of the
// writer and endpoints may authorize wire operations. Test fixtures verify
// once and then run multi-minute choreographies they cannot re-verify
// inside, exactly like the evidence tickets in remote_req — and no test
// derives meaning from wall-clock expiry itself.
#[cfg(not(test))]
const FRESH_SECONDS: u64 = 90;
#[cfg(test)]
const FRESH_SECONDS: u64 = 3600;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Invalid(&'static str),
    Read { repo: String, detail: String },
    Write { repo: String, detail: String },
    RefMoved,
    HistoryPending,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(detail) => f.write_str(detail),
            Self::Read { repo, detail } => write!(f, "REQ read {repo}/{BRANCH}: {detail}"),
            Self::Write { repo, detail } => write!(f, "REQ write {repo}/{BRANCH}: {detail}"),
            Self::RefMoved => f.write_str("REQ exchange ref moved; refetch and retry"),
            Self::HistoryPending => f.write_str("retrieving more REQ exchange history; retrying"),
        }
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Sender,
    Recipient,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriterRef {
    repo: String,
    github_id: i64,
    full_ref: String,
}

impl WriterRef {
    fn new(fact: &EndpointFact) -> Self {
        Self {
            repo: fact.repo.clone(),
            github_id: fact.github_id,
            full_ref: REF.into(),
        }
    }
}

/// Anchor revision pins discovery, but is deliberately not part of binding
/// equality: unrelated graph edits and a project display rename keep a route. A changed
/// canonical owner, UUID, anchor/ref, endpoint or writer never inherits it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    anchor: Identity,
    endpoints: Route,
    sender_writer: WriterRef,
    recipient_writer: WriterRef,
}

impl Binding {
    pub(super) fn validate(&self) -> Result<()> {
        validate_identity(&self.anchor).map_err(|_| Error::Invalid("invalid REQ anchor"))?;
        if self.anchor.pointer.dev_ref.eq_ignore_ascii_case(BRANCH)
            || self.sender_writer.repo != self.endpoints.sender
            || self.recipient_writer.repo != self.endpoints.recipient
            || [Side::Sender, Side::Recipient].iter().any(|&side| {
                let writer = self.writer(side);
                writer.github_id <= 0 || writer.full_ref != REF
            })
            || self.sender_writer.github_id == self.recipient_writer.github_id
        {
            return Err(Error::Invalid("invalid REQ writer identity or ref"));
        }
        self.key().map(|_| ())
    }

    pub fn key(&self) -> Result<String> {
        self.endpoints
            .key()
            .map_err(|_| Error::Invalid("invalid REQ endpoint pair"))
    }

    pub fn anchor(&self) -> &Identity {
        &self.anchor
    }

    pub fn writer_repo(&self, side: Side) -> &str {
        &self.writer(side).repo
    }

    pub fn writer_id(&self, side: Side) -> i64 {
        self.writer(side).github_id
    }

    fn writer(&self, side: Side) -> &WriterRef {
        match side {
            Side::Sender => &self.sender_writer,
            Side::Recipient => &self.recipient_writer,
        }
    }
}

pub struct Discovery {
    anchor: Identity,
    endpoints: Route,
    revision: String,
    checked: Instant,
}

impl Discovery {
    pub fn fetch(
        db: &AppDb,
        git: &GitBinary,
        anchor: &Identity,
        endpoints: &Route,
    ) -> Result<Self> {
        let verified = verify_anchor(db, git, anchor).map_err(|detail| Error::Read {
            repo: anchor.pointer.anchor.clone(),
            detail,
        })?;
        Self::from_anchor(verified, endpoints)
    }

    pub(super) fn from_anchor(verified: VerifiedAnchor, endpoints: &Route) -> Result<Self> {
        if !verified.payload.routes.contains(endpoints) {
            return Err(Error::Invalid(
                "canonical topology does not propose this ordered REQ route",
            ));
        }
        validate_identity(&verified.identity).map_err(|_| Error::Invalid("invalid REQ anchor"))?;
        endpoints
            .key()
            .map_err(|_| Error::Invalid("invalid REQ endpoint pair"))?;
        Ok(Self {
            anchor: verified.identity,
            endpoints: endpoints.clone(),
            revision: verified.revision,
            checked: Instant::now(),
        })
    }

    /// Git topology proposes slugs; only independent, current GitHub facts
    /// can supply the immutable IDs for those exact ordered endpoints.
    pub fn bind(&self, evidence: &EndpointEvidence) -> Result<Binding> {
        if !is_fresh(self.checked) || !is_fresh(evidence.checked) {
            return Err(Error::Invalid("REQ discovery or endpoint evidence expired"));
        }
        let binding = Binding {
            anchor: self.anchor.clone(),
            endpoints: self.endpoints.clone(),
            sender_writer: WriterRef::new(evidence.fact(&self.endpoints.sender)?),
            recipient_writer: WriterRef::new(evidence.fact(&self.endpoints.recipient)?),
        };
        binding.validate()?;
        Ok(binding)
    }

    pub fn anchor_revision(&self) -> &str {
        &self.revision
    }
}

/// Current registration and owner/admin verification, independent of shared
/// mode. A peer clone, a graph, Git read access, and commit headers are not this.
pub struct LocalWriter {
    repo: String,
    login: String,
    github_id: i64,
    checked: Instant,
}

impl LocalWriter {
    pub fn verify(db: &AppDb, git: &GitBinary, repo_id: i64) -> Result<Self> {
        Self::verify_inner(db, git, repo_id, None)
    }

    pub(super) fn verify_with_evidence(
        db: &AppDb,
        git: &GitBinary,
        repo_id: i64,
        evidence: &EndpointEvidence,
    ) -> Result<Self> {
        Self::verify_inner(db, git, repo_id, Some(evidence))
    }

    /// Revocation-time writer verification. Fresh authenticated facts must
    /// prove administration of exactly this registered writer; the peer
    /// endpoint is deliberately not part of this evidence because consent is
    /// being withdrawn precisely when it may no longer be reachable or
    /// verifiable. Repository visibility is irrelevant to withdrawal.
    pub(crate) fn verify_revocation(
        db: &AppDb,
        git: &GitBinary,
        repo_id: i64,
        facts: &Evidence,
        observed_at: Instant,
    ) -> Result<Self> {
        let account = facts
            .account
            .as_ref()
            .filter(|account| account.id > 0 && ss::is_valid_login(&account.login))
            .ok_or(Error::Invalid(
                "REQ revocation evidence has no authenticated GitHub account",
            ))?;
        if !is_fresh(observed_at) {
            return Err(Error::Invalid("REQ revocation evidence is expired"));
        }
        let login = account.login.to_ascii_lowercase();
        Self::verify_registered(db, git, repo_id, |(slug, registered, github_id)| {
            registered == login
                && facts.repos.iter().any(|fact| {
                    fact.full_name.eq_ignore_ascii_case(slug)
                        && fact.github_id == github_id
                        && fact.can_administer
                })
        })
    }

    fn verify_inner(
        db: &AppDb,
        git: &GitBinary,
        repo_id: i64,
        evidence: Option<&EndpointEvidence>,
    ) -> Result<Self> {
        let authorized = |(slug, login, github_id): (&str, &str, i64)| {
            if let Some(evidence) = evidence {
                is_fresh(evidence.checked)
                    && evidence.login == login
                    && evidence
                        .fact(slug)
                        .is_ok_and(|f| f.github_id == github_id && f.can_administer)
            } else {
                ss::main_is_trusted(slug, login, &ss::AdminVerified::load(db))
            }
        };
        Self::verify_registered(db, git, repo_id, authorized)
    }

    /// Registration and checkout consistency independent of how writer
    /// administration is proven. `authorized` receives the exact registered
    /// slug, login and repository ID and decides the administration claim.
    fn verify_registered(
        db: &AppDb,
        git: &GitBinary,
        repo_id: i64,
        authorized: impl FnOnce((&str, &str, i64)) -> bool,
    ) -> Result<Self> {
        let repo = db
            .get_repository(repo_id)
            .map_err(|_| Error::Invalid("REQ writer is not a registered repository"))?;
        let slug = repo
            .github_name
            .ok_or(Error::Invalid("REQ writer has no GitHub identity"))?
            .to_ascii_lowercase();
        require_slug(&slug).map_err(|_| Error::Invalid("invalid registered REQ writer slug"))?;
        let github_id = repo.github_id.filter(|id| *id > 0).ok_or(Error::Invalid(
            "REQ writer GitHub repository ID is not verified",
        ))?;
        let login = db
            .github_login()
            .ok_or(Error::Invalid("REQ writer has no verified login"))?
            .to_ascii_lowercase();
        if !ss::is_valid_login(&login) || !authorized((&slug, &login, github_id)) {
            return Err(Error::Invalid(
                "REQ writer requires the registered repo's owner or verified admin",
            ));
        }
        let path = repo
            .local_path
            .as_deref()
            .ok_or(Error::Invalid("REQ writer has no registered checkout"))?;
        let origin = git_sync::origin_url_of_worktree_root(git, Path::new(path))
            .map_err(|_| Error::Invalid("REQ writer checkout does not have a single origin"))?;
        if !git_ops::remote_matches_github(&origin, &slug) {
            return Err(Error::Invalid(
                "REQ writer checkout origin differs from the registered repo",
            ));
        }
        Ok(Self {
            repo: slug,
            login,
            github_id,
            checked: Instant::now(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    #[default]
    Private,
    ApprovedPublic,
}

struct EndpointFact {
    repo: String,
    github_id: i64,
    visibility: Visibility,
    can_administer: bool,
}

/// A fresh pair of facts for the current account, using the same account/repo
/// evidence shape as topology publication. This is not a wire or store type.
pub struct EndpointEvidence {
    login: String,
    repos: [EndpointFact; 2],
    checked: Instant,
}

impl EndpointEvidence {
    /// Call only on fresh facts from the authenticated GitHub provider, not
    /// from persisted claims, a Git fetch, or an offer/ack. Pass the trusted
    /// local observation time; constructing this type does not renew evidence.
    pub fn from_authenticated(facts: &Evidence, observed_at: Instant) -> Result<Self> {
        let account = facts
            .account
            .as_ref()
            .filter(|account| account.id > 0 && ss::is_valid_login(&account.login))
            .ok_or(Error::Invalid(
                "REQ endpoint evidence has no authenticated GitHub account",
            ))?;
        let [first, second] = facts.repos.as_slice() else {
            return Err(Error::Invalid(
                "REQ endpoint evidence must include exactly two repositories",
            ));
        };
        let validate = |fact: &RepoFact| -> Result<EndpointFact> {
            let repo = fact.full_name.to_ascii_lowercase();
            require_slug(&repo)
                .map_err(|_| Error::Invalid("invalid REQ evidence repository slug"))?;
            if fact.github_id <= 0 {
                return Err(Error::Invalid(
                    "REQ endpoint evidence requires positive repository IDs",
                ));
            }
            Ok(EndpointFact {
                repo,
                github_id: fact.github_id,
                visibility: fact.visibility,
                can_administer: fact.can_administer,
            })
        };
        let repos = [validate(first)?, validate(second)?];
        if repos[0].repo == repos[1].repo || repos[0].github_id == repos[1].github_id {
            return Err(Error::Invalid(
                "REQ endpoint evidence repeats a repository name or ID",
            ));
        }
        if !is_fresh(observed_at) {
            return Err(Error::Invalid(
                "REQ endpoint evidence is expired or dated in the future",
            ));
        }
        Ok(Self {
            login: account.login.to_ascii_lowercase(),
            repos,
            checked: observed_at,
        })
    }

    fn fact(&self, repo: &str) -> Result<&EndpointFact> {
        self.repos
            .iter()
            .find(|fact| fact.repo == repo)
            .ok_or(Error::Invalid(
                "REQ evidence does not match the exact endpoint repository slug",
            ))
    }
}

fn is_fresh(checked: Instant) -> bool {
    Instant::now()
        .checked_duration_since(checked)
        .is_some_and(|age| age.as_secs() < FRESH_SECONDS)
}

/// Persist on the install, never on the wire. The approval covers the exact
/// route identity metadata and destination repository audience. Public body
/// and receipt Markdown still require separate positive disclosure approval.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    binding: Binding,
    side: Side,
    login: String,
    audience: Audience,
    consent: uuid::Uuid,
}

impl Approval {
    /// Call only for explicit local consent (or the spec's already verified
    /// matching connection with the same audience approval). Not a discovery
    /// fallback. The recipient's approval is mandatory, including on private refs.
    pub fn approve_metadata(
        discovery: &Discovery,
        writer: &LocalWriter,
        evidence: &EndpointEvidence,
        side: Side,
        approved: Audience,
    ) -> Result<Self> {
        let approval = Self {
            binding: discovery.bind(evidence)?,
            side,
            login: writer.login.clone(),
            audience: approved,
            consent: uuid::Uuid::new_v4(),
        };
        approval.check(discovery, writer, evidence)?;
        Ok(approval)
    }

    pub fn binding(&self) -> &Binding {
        &self.binding
    }

    pub(super) fn audience(&self) -> Audience {
        self.audience
    }

    /// Withdrawal of consent must not depend on what consent itself required:
    /// the peer endpoint may be gone, the audience may have changed, and the
    /// canonical edge may have been removed. The persisted approval still
    /// authorizes removing exactly its own consent when the same writer is
    /// freshly verified; nothing here authorizes delivery of any content.
    fn check_revocation(&self, writer: &LocalWriter) -> Result<()> {
        self.binding.validate()?;
        if !is_fresh(writer.checked)
            || self.consent.is_nil()
            || self.binding.writer_repo(self.side) != writer.repo
            || self.binding.writer_id(self.side) != writer.github_id
            || self.login != writer.login
        {
            return Err(Error::Invalid(
                "REQ revocation approval does not match the freshly verified writer",
            ));
        }
        Ok(())
    }

    fn check(
        &self,
        discovery: &Discovery,
        writer: &LocalWriter,
        evidence: &EndpointEvidence,
    ) -> Result<()> {
        let current = discovery.bind(evidence)?;
        if !is_fresh(writer.checked) {
            return Err(Error::Invalid("REQ local writer evidence expired"));
        }
        if self.consent.is_nil()
            || self.binding != current
            || current.writer_repo(self.side) != writer.repo
            || current.writer_id(self.side) != writer.github_id
            || self.login != writer.login
            || evidence.login != writer.login
        {
            return Err(Error::Invalid(
                "REQ approval does not match the current route, endpoint IDs or writer",
            ));
        }
        let audience = match evidence.fact(&writer.repo)?.visibility {
            Visibility::Private => Audience::Private,
            Visibility::Public => Audience::ApprovedPublic,
            Visibility::Internal | Visibility::Unknown => {
                return Err(Error::Invalid("REQ writer audience is internal or unknown"));
            }
        };
        if self.audience != audience {
            return Err(Error::Invalid(
                "REQ approval does not match the current writer audience",
            ));
        }
        Ok(())
    }
}

/// Canonical full basename (not a path or a response/implementation file).
/// Keep the existing `REQ-001.md` and `REQ-001_slug.md` forms; compare the
/// Windows-equivalent case of names too when validating a lane.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ReqName(String);

impl ReqName {
    pub fn new(name: &str) -> Result<Self> {
        let stem = name
            .strip_prefix("REQ-")
            .and_then(|name| name.strip_suffix(".md"))
            .ok_or(Error::Invalid("expected a full REQ body filename"))?;
        let lower = stem.to_ascii_lowercase();
        if stem.is_empty()
            || name.encode_utf16().count() + ".response".len() > 255
            || name
                .chars()
                .any(|c| c.is_control() || "\\/:*?\"<>|[]".contains(c))
            || [".response", ".impl", ".ack", ".done"]
                .iter()
                .any(|suffix| lower.ends_with(suffix))
        {
            return Err(Error::Invalid("invalid REQ body filename"));
        }
        Ok(Self(name.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn response_name(&self) -> String {
        format!(
            "{}.response.md",
            self.0.strip_suffix(".md").expect("validated REQ name")
        )
    }
}

impl TryFrom<String> for ReqName {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::new(&value)
    }
}

impl From<ReqName> for String {
    fn from(name: ReqName) -> Self {
        name.0
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Revision(String);

/// Digest of the full reviewed repository visibility map, ordered by repository
/// name so both writers derive the same value from the same posture.
pub(super) fn visibility_attestation(audiences: &BTreeMap<String, Visibility>) -> Revision {
    let canonical = serde_json::to_vec(audiences).expect("visibility map is JSON-serializable");
    Revision::of(&canonical)
}

impl Revision {
    pub fn of(bytes: &[u8]) -> Self {
        Self(format!("{:x}", Sha256::digest(bytes)))
    }
}

impl TryFrom<String> for Revision {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        if value.len() != 64
            || !value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::Invalid("invalid REQ content revision"));
        }
        Ok(Self(value))
    }
}

impl From<Revision> for String {
    fn from(revision: Revision) -> Self {
        revision.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRevision {
    pub binding: Binding,
    pub name: ReqName,
    pub body: Revision,
}

impl RequestRevision {
    pub fn new(binding: &Binding, name: &ReqName, body: &[u8]) -> Self {
        Self {
            binding: binding.clone(),
            name: name.clone(),
            body: Revision::of(body),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseVia {
    SenderImplementation,
    SenderConfirmation,
}

/// Persist locally before retrying a close after a restart; do not tear down
/// the local sender files until `Session::publish` settles this exact intent.
/// A local sender-scoped implementation marker may produce the first variant;
/// a transported `.impl.md` or `.response.md` cannot produce either.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseIntent {
    request: RequestRevision,
    via: CloseVia,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Closure {
    request: RequestRevision,
    pub via: CloseVia,
}

impl Closure {
    pub fn request(&self) -> &RequestRevision {
        &self.request
    }

    /// Compare bytes from the exact local lane and basename immediately before
    /// teardown; a newer independent edit is not this closed request.
    pub fn allows_prune(&self, current: &RequestRevision) -> bool {
        &self.request == current
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Disclosure {
    Private,
    ExplicitlyPublic,
}

pub enum Action<'a> {
    Offer,
    WithdrawOffer,
    Acknowledge,
    RevokeAcknowledgement,
    Send {
        name: &'a ReqName,
        expected_active: Option<&'a Revision>,
        markdown: &'a str,
        disclosure: Disclosure,
    },
    Respond {
        request: &'a RequestRevision,
        expected_response: Option<&'a Revision>,
        markdown: &'a str,
        disclosure: Disclosure,
    },
    Close(&'a CloseIntent),
    /// Caller has reconciled the exact local revision (or it is already
    /// absent) before publishing recipient absence. Not a deletion command.
    RecordAbsence(&'a Closure),
}

#[derive(Debug, Eq, PartialEq)]
pub enum Outcome {
    Published,
    /// No new commit, including a replay of a retired body. Not a delivery receipt.
    AlreadyCurrent,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Document {
    pub revision: Revision,
    pub markdown: String,
}

#[derive(Debug, Eq, PartialEq)]
pub struct OpenRequest {
    pub request: RequestRevision,
    pub markdown: String,
    pub response: Option<Document>,
    /// A peer receipt exists but does not refer to the active body. It cannot
    /// be imported; use its digest only as the CAS when replacing that receipt.
    pub stale_response: Option<Revision>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosedRequest {
    pub closure: Closure,
    pub recipient_absent: bool,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Progress {
    pub acknowledged: bool,
    pub open: Option<OpenRequest>,
    pub closed: Vec<ClosedRequest>,
    /// Every retired revision of this name, however it retired. The wire
    /// never re-activates these exact bytes, so scheduling them again only
    /// starves later filenames: reconciliation treats them as terminal.
    pub retired: Vec<Revision>,
}

/// Durable on-install compare-and-swap state for one exact route/name.
/// Load, settle, and persist under the caller's lane lock/transaction BEFORE
/// acting on local files. Never deserialize a checkpoint from Git or IPC.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    binding: Binding,
    name: ReqName,
    generation: u64,
    closed: Vec<ClosedRequest>,
}

impl Checkpoint {
    pub fn new(binding: &Binding, name: &ReqName) -> Self {
        Self {
            binding: binding.clone(),
            name: name.clone(),
            generation: 0,
            closed: Vec::new(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn settle(
        &mut self,
        generation: u64,
        binding: &Binding,
        mut progress: Progress,
    ) -> Result<Progress> {
        if self.generation != generation {
            return Err(Error::Invalid(
                "stale REQ observation; refetch before changing the local lane",
            ));
        }
        if &self.binding != binding
            || self.closed.iter().any(|r| {
                r.closure.request.binding != self.binding || r.closure.request.name != self.name
            })
            || self
                .closed
                .windows(2)
                .any(|r| r[0].closure.request.body >= r[1].closure.request.body)
        {
            return Err(Error::Invalid(
                "REQ checkpoint has a different lane or invalid scoped evidence",
            ));
        }
        let next = self
            .generation
            .checked_add(1)
            .ok_or(Error::Invalid("REQ checkpoint generation exhausted"))?;
        let mut closed = self.closed.clone();
        for record in &progress.closed {
            let request = &record.closure.request;
            match closed.binary_search_by(|row| row.closure.request.body.cmp(&request.body)) {
                Ok(i) if closed[i].closure == record.closure => {
                    closed[i].recipient_absent |= record.recipient_absent
                }
                Ok(_) => {
                    return Err(Error::Invalid(
                        "REQ sender contradicted immutable close evidence",
                    ))
                }
                Err(i) => closed.insert(i, record.clone()),
            }
        }
        if progress.open.as_ref().is_some_and(|open| {
            closed
                .iter()
                .any(|row| row.closure.allows_prune(&open.request))
        }) {
            progress.open = None;
        }
        progress.closed = closed.clone();
        self.closed = closed;
        self.generation = next;
        Ok(progress)
    }
}

#[cfg(test)]
mod tests;
