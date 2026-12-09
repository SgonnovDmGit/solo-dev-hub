//! The shared writer's owner publishes the binding on its already enrolled
//! owner ref. A contributor only needs access to that same repository, and
//! publishes to their own enrolled ref; they never become an exchange writer.
use super::*;
use crate::git_sync;
use crate::sync::shared::{
    self,
    req_lanes::{Snapshot, CONTROL, DOCS},
};
use crate::sync::topology::exchange::Audience;
use std::{path::Path, process::Command};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    binding: Binding,
    sender: bool,
    consent: Uuid,
    active: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    renewed: bool,
    // Absent in the existing private wire format. The explicit public
    // metadata review covers this anchor and both endpoint identities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public: Option<PublicMetadata>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicMetadata {
    format: u32,
    anchor_id: i64,
    reverse: bool,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublicReview {
    pub generation: Uuid,
    pub body: Option<Revision>,
    binding: Revision,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Scope {
    pub fn new(route: &Installed, reverse: bool) -> Self {
        let public = (route.approvals[usize::from(reverse)].audience() == Audience::ApprovedPublic)
            .then(|| PublicMetadata {
                format: 1,
                anchor_id: route.link.anchor_id.unwrap_or_default(),
                reverse,
            });
        Self {
            binding: route.approvals[usize::from(reverse)].binding().clone(),
            sender: route.side(reverse) == Side::Sender,
            consent: route.consent_generation,
            active: !route.revoked,
            renewed: route.renewed_private,
            public,
        }
    }

    pub fn is_public(&self) -> bool {
        self.public.is_some()
    }

    pub fn generation(&self) -> Option<Uuid> {
        (self.renewed || self.is_public()).then_some(self.consent)
    }

    /// Exactly one deactivation must separate distinct active consents.
    fn may_replace(&self, old: &Self) -> bool {
        self.binding == old.binding
            && self.sender == old.sender
            && match (old.active, self.active) {
                (true, false) => self.public == old.public,
                (false, true) => (self.renewed || self.is_public()) && self.consent != old.consent,
                _ => false,
            }
    }

    fn side(&self) -> Side {
        if self.sender {
            Side::Sender
        } else {
            Side::Recipient
        }
    }

    fn key(&self) -> Result<String, String> {
        self.binding.key().map_err(|e| e.to_string())
    }

    fn control(&self) -> Result<String, String> {
        Ok(format!("{CONTROL}/{}.json", self.key()?))
    }

    pub fn dir(&self) -> Result<String, String> {
        let direction = if self.sender { "outbox" } else { "inbox" };
        Ok(format!("{DOCS}/{direction}/{}", self.key()?))
    }

    fn path_kind(&self, path: &str) -> Result<Option<Artifact>, String> {
        let dir = self.dir()?;
        if path == dir || dir.starts_with(&format!("{path}/")) {
            return Err("remote REQ lane is not a Git directory".into());
        }
        let Some(name) = path.strip_prefix(&format!("{dir}/")) else {
            return Ok(None);
        };
        if let Some(base) = name.strip_suffix(".response.md") {
            return Ok(ReqName::new(&format!("{base}.md"))
                .ok()
                .map(|_| Artifact::Response));
        }
        if let Some(base) = name.strip_suffix(".impl.md") {
            return Ok((self.sender && ReqName::new(&format!("{base}.md")).is_ok())
                .then_some(Artifact::Marker));
        }
        Ok(ReqName::new(name).ok().map(|_| Artifact::Body))
    }

    fn authored(&self, kind: Artifact) -> bool {
        matches!(
            (self.sender, kind),
            (true, Artifact::Body | Artifact::Marker) | (false, Artifact::Response)
        )
    }

    fn valid_for(&self, repo: &Repository, path: &str) -> Result<(), String> {
        self.binding.validate().map_err(|e| e.to_string())?;
        if self.control()? != path
            || self.consent.is_nil()
            || repo.github_id != Some(self.binding.writer_id(self.side()))
            || !repo.github_name.as_deref().is_some_and(|slug| {
                slug.eq_ignore_ascii_case(self.binding.writer_repo(self.side()))
            })
        {
            return Err(
                "remote REQ shared control does not name this exact writer and route".into(),
            );
        }
        if let Some(metadata) = &self.public {
            let link = self.public_link().expect("checked public descriptor");
            if metadata.format != 1
                || metadata.anchor_id <= 0
                || [Side::Sender, Side::Recipient].iter().any(|&side| {
                    self.binding.writer_repo(side) == link.anchor.pointer.anchor
                        && self.binding.writer_id(side) != metadata.anchor_id
                })
            {
                return Err("invalid public remote REQ metadata version or anchor ID".into());
            }
        }
        Ok(())
    }

    fn public_link(&self) -> Option<Link> {
        let metadata = self.public.as_ref()?;
        let (s, m) = if metadata.reverse {
            (Side::Recipient, Side::Sender)
        } else {
            (Side::Sender, Side::Recipient)
        };
        Some(Link {
            version: 1,
            anchor: self.binding.anchor().clone(),
            server: self.binding.writer_repo(s).into(),
            server_id: Some(self.binding.writer_id(s)),
            microservice: self.binding.writer_repo(m).into(),
            microservice_id: Some(self.binding.writer_id(m)),
            anchor_id: Some(metadata.anchor_id),
        })
    }

    fn body_path(&self, path: &str) -> Option<String> {
        path.strip_suffix(if self.sender {
            ".impl.md"
        } else {
            ".response.md"
        })
        .map(|base| format!("{base}.md"))
    }

    pub fn public_path(&self, name: &ReqName) -> Result<String, String> {
        let file = if self.sender {
            name.as_str().to_owned()
        } else {
            name.response_name()
        };
        Ok(format!("{}/{file}", self.dir()?))
    }

    fn author_body(
        &self,
        snap: &Snapshot<'_>,
        tip: &str,
        path: &str,
    ) -> Result<Option<Revision>, String> {
        let Some(body) = self.body_path(path) else {
            return Ok(None);
        };
        let own = snap.pair(tip, &body, CAP)?;
        let owner = snap.pair(snap.owner_tip(), &body, CAP)?;
        if own.clock.is_none() || own.clock != owner.clock || own.text != owner.text {
            return Ok(None);
        }
        Ok(own.text.as_deref().map(Revision::of))
    }

    // An explicit implementation marker may disclose the hash of the
    // already-public body, not arbitrary additional Markdown.
    fn public_marker(
        &self,
        snap: &Snapshot<'_>,
        tip: &str,
        path: &str,
        bytes: &[u8],
    ) -> Result<bool, String> {
        Ok(self.author_body(snap, tip, path)?.is_some_and(|hash| {
            let line = sync_pass::marker_line(hash);
            bytes
                .strip_suffix(b"\r\n")
                .or_else(|| bytes.strip_suffix(b"\n"))
                .unwrap_or(bytes)
                == line.as_bytes()
        }))
    }
}

pub(super) fn installed(db: &AppDb, route: &Installed) -> Result<bool, String> {
    let state = db.get_shared_state(route.local_id).map_err(db_error)?;
    Ok(state.shared_mode)
}

pub(super) fn setup(
    scope: &Scope,
    snap: &Snapshot<'_>,
    repo: &Repository,
    spawn: &mut crate::git_sync::PushSpawn<'_>,
) -> Result<bool, String> {
    if !snap.is_owner() {
        return Err("only the enrolled owner may install a shared REQ lane".into());
    }
    let path = scope.control()?;
    scope.valid_for(repo, &path)?;
    if let Some(bytes) = snap.read_blob(snap.owner_tip(), &path, 8192)? {
        let old: Scope = serde_json::from_slice(&bytes).map_err(|err| format!("{path}: {err}"))?;
        if old == *scope {
            return Ok(false);
        }
        old.valid_for(repo, &path)?;
        // An already inactive, verified descriptor for this exact binding
        // and direction satisfies the withdrawal whichever generation
        // deactivated it: deactivation is monotone and never reactivates
        // by itself.
        if !scope.active && !old.active && old.binding == scope.binding && old.sender == scope.sender
        {
            return Ok(false);
        }
        // The owner may renew exactly this binding after publishing its
        // deactivation, but cannot replace an active consent.
        if !scope.may_replace(&old) {
            return Err(
                "existing shared remote REQ lane has a different consent or binding".into(),
            );
        }
    } else if !scope.active {
        return Ok(false);
    }
    snap.publish(
        &[crate::git_sync::FileChange {
            rel_path: path.into(),
            content: Some(crate::git_sync::FileContent::Bytes(
                serde_json::to_vec(scope).map_err(|err| err.to_string())?,
            )),
        }],
        Vec::new(),
        None,
        spawn,
    )
    .map(|published| published.is_some())
}

/// The live descriptor carries the generation of the installation that
/// activated it — an active descriptor cannot be overwritten, so this
/// attribution is reliable. A withdrawal whose preserved generation does
/// not match is cleaning up an older grant: the live descriptor belongs to
/// a newer activation and is outside this withdrawal entirely. Rows
/// persisted before generation-preserving revocation have no evidence to
/// compare and fall back to the binding-only behaviour.
/// What a withdrawal may do with a live descriptor of the same binding.
#[derive(Debug, Eq, PartialEq)]
enum Withdrawal {
    /// The preserved withdrawal generation matches the live descriptor:
    /// deactivating it retires exactly the consent being withdrawn.
    Covers,
    /// The live descriptor carries a different generation, which can only
    /// belong to a newer activation — an active descriptor cannot be
    /// overwritten, so the live generation is never the withdrawn one.
    /// The withdrawal is complete without touching it.
    ForeignGeneration,
    /// A withdrawal queued before generation-preserving revocation carries
    /// no attribution. Deactivating on binding alone could retire a
    /// sibling's independently renewed grant; completing without
    /// deactivating could strand the withdrawal's own active control.
    /// Neither is decidable locally, so the cleanup must surface as
    /// unresolved instead of guessing in either direction.
    Unattributed,
}

fn withdrawal_decision(live: uuid::Uuid, withdrawn: Option<uuid::Uuid>) -> Withdrawal {
    match withdrawn {
        None => Withdrawal::Unattributed,
        Some(generation) if generation == live => Withdrawal::Covers,
        Some(_) => Withdrawal::ForeignGeneration,
    }
}

/// Revocation-mode source withdrawal through the light owner authority.
/// Deactivation inverts `active` in the exact existing descriptor, which
/// is idempotent by construction; an absent or already inactive verified
/// descriptor satisfies the withdrawal whichever generation produced it.
/// The checked push inside `publish_control` is the remote confirmation
/// required before completion may be reported.
pub(super) fn deactivate(
    scope: &Scope,
    withdrawn_generation: Option<uuid::Uuid>,
    owner: &mut crate::sync::shared::req_lanes::OwnerRef<'_>,
    repo: &Repository,
    spawn: &mut crate::git_sync::PushSpawn<'_>,
) -> Result<(), String> {
    let path = scope.control()?;
    scope.valid_for(repo, &path)?;
    let Some(bytes) = owner.read_blob(&path, 8192)? else {
        // Absence is not durable evidence: a sibling installation holding
        // the same grant can have first-time setup in flight, and nothing
        // re-observes this source once the withdrawal completes — the
        // control would stay active for every shared participant. The
        // retirement is made durable on the same serialization domain the
        // creation uses, the owner ref itself: the inactive descriptor
        // carrying the withdrawn generation lease-serializes against any
        // in-flight setup push, so whichever lands first, the loser
        // re-reads on retry and converges — the same-generation setup is
        // blocked by the distinct-consent replacement rule, or the
        // withdrawal finds the live descriptor and deactivates it.
        let Some(generation) = withdrawn_generation else {
            // Without attribution no correct tombstone exists; bare
            // absence is all a legacy withdrawal can certify.
            return Ok(());
        };
        let mut tombstone = scope.clone();
        tombstone.consent = generation;
        tombstone.active = false;
        tombstone.renewed = false;
        return owner.publish_control(
            &path,
            serde_json::to_vec(&tombstone).map_err(|err| err.to_string())?,
            spawn,
        );
    };
    let mut old: Scope = serde_json::from_slice(&bytes).map_err(|err| format!("{path}: {err}"))?;
    old.valid_for(repo, &path)?;
    if old.binding != scope.binding || old.sender != scope.sender {
        return Err("shared remote REQ control names a different consent or binding".into());
    }
    if !old.active {
        return Ok(());
    }
    match withdrawal_decision(old.consent, withdrawn_generation) {
        Withdrawal::Covers => {}
        Withdrawal::ForeignGeneration => return Ok(()),
        Withdrawal::Unattributed => {
            return Err(
                "shared remote REQ control cleanup is unresolved: the withdrawal predates                  generation attribution, and the live descriptor cannot be safely assigned                  to either grant"
                    .into(),
            );
        }
    }
    old.active = false;
    owner.publish_control(
        &path,
        serde_json::to_vec(&old).map_err(|err| err.to_string())?,
        spawn,
    )
}

const CAP: u64 = 256 * 1024;

/// A checkout may be offline throughout revoke and renewal. Its first
/// verified observation of the new consent takes a durable baseline of
/// existing authored bytes. Those bytes are not new intent, even after
/// restart, and stay where the user left them. Only a different edit (or a
/// new filename) may enter the new generation.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct WorktreeFence(BTreeMap<String, Revision>);

impl WorktreeFence {
    pub fn allows(&self, path: &str, bytes: &[u8]) -> bool {
        self.0.get(path) != Some(&Revision::of(bytes))
    }
}

impl Scope {
    pub fn worktree_fence(
        &self,
        db: &AppDb,
        local_id: i64,
        root: &Path,
        persist: impl FnOnce(&str, &str) -> Result<WorktreeFence, String>,
    ) -> Result<WorktreeFence, String> {
        let Some(generation) = self.renewed.then_some(self.consent) else {
            return Ok(WorktreeFence::default());
        };
        let checkout = String::from(Revision::of(root.to_string_lossy().as_bytes()));
        let key = format!(
            "remote_req_fence:{local_id}:{}:{checkout}:{generation}",
            self.key()?
        );
        if let Some(saved) = load_worktree_fence(&db.conn.lock().unwrap(), &key)? {
            return Ok(saved);
        }
        let dir = self.dir()?;
        let local_dir = root.join(&dir);
        let mut fence = WorktreeFence::default();
        if sync_pass::safe_dirs(root, &local_dir, false)? {
            for entry in std::fs::read_dir(&local_dir).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let filename = entry.file_name();
                let Some(name) = filename.to_str() else {
                    continue;
                };
                let path = format!("{dir}/{name}");
                if self
                    .path_kind(&path)?
                    .is_some_and(|kind| self.authored(kind))
                {
                    if let Some(text) = sync_pass::read(root, &entry.path())? {
                        fence.0.insert(path, Revision::of(text.as_bytes()));
                    }
                }
            }
        }
        persist(
            &key,
            &serde_json::to_string(&fence).map_err(|e| e.to_string())?,
        )
    }
}

fn load_worktree_fence(conn: &Connection, key: &str) -> Result<Option<WorktreeFence>, String> {
    conn.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
        r.get::<_, String>(0)
    })
    .optional()
    .map_err(db_error)?
    .map(|v| serde_json::from_str(&v).map_err(|e| e.to_string()))
    .transpose()
}

pub(super) fn save_worktree_fence(
    conn: &Connection,
    key: &str,
    value: &str,
) -> Result<WorktreeFence, String> {
    conn.execute(
        "INSERT OR IGNORE INTO settings(key,value) VALUES (?1,?2)",
        [key, value],
    )
    .map_err(db_error)?;
    load_worktree_fence(conn, key)?.ok_or("missing private REQ generation fence".into())
}

pub(super) fn require_installed(scope: &Scope, snap: &Snapshot<'_>) -> Result<(), String> {
    let bytes = snap
        .read_blob(snap.owner_tip(), &scope.control()?, 8192)?
        .ok_or("shared remote REQ binding has not been published")?;
    let current: Scope = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if !snap.is_owner() || current != *scope || !scope.active {
        return Err("shared remote REQ binding changed or is unavailable".into());
    }
    Ok(())
}

pub(super) struct PublicAuthor<'a> {
    pub db: &'a AppDb,
    pub auth: &'a Credentials,
    pub repo_id: i64,
    pub account_id: i64,
}

impl PublicAuthor<'_> {
    fn key(&self, scope: &Scope, snap: &Snapshot<'_>, path: &str) -> Result<String, String> {
        let identity = serde_json::to_vec(&(
            review_binding(scope, self.repo_id, snap.root, &snap.branch, self.auth)?,
            self.account_id,
            path,
        ))
        .map_err(|e| e.to_string())?;
        Ok(format!(
            "{PUBLIC_DRAFT}{}",
            String::from(Revision::of(&identity))
        ))
    }

    fn allows(
        &self,
        scope: &Scope,
        snap: &Snapshot<'_>,
        path: &str,
        bytes: &[u8],
    ) -> Result<bool, String> {
        let Some(saved) = self
            .db
            .get_setting(&self.key(scope, snap, path)?)
            .map_err(db_error)?
        else {
            return Ok(false);
        };
        let (approved, body): (Revision, Option<Revision>) =
            serde_json::from_str(&saved).map_err(|err| err.to_string())?;
        Ok(approved == Revision::of(bytes)
            && (scope.sender || body.is_some())
            && body == scope.author_body(snap, snap.own_tip(), path)?)
    }

    pub fn approve(
        &self,
        scope: &Scope,
        snap: &Snapshot<'_>,
        name: &ReqName,
        expected: Revision,
        review: &PublicReview,
        save: impl FnOnce(&str, &str) -> Result<(), String>,
    ) -> Result<(), String> {
        if !scope.active
            || !scope.is_public()
            || scope.consent != review.generation
            || review_binding(scope, self.repo_id, snap.root, &snap.branch, self.auth)?
                != review.binding
        {
            return Err("public remote REQ binding changed; review the revision again".into());
        }
        let path = scope.public_path(name)?;
        snap.unstaged(&path)?;
        if let Some(body) = scope.body_path(&path) {
            snap.unstaged(&body)?;
            if !snap.clean_path(&body)? {
                return Err("the checkout request body has independent edits; review the committed request first".into());
            }
        }
        let body = scope.author_body(snap, snap.own_tip(), &path)?;
        if body != review.body || (!scope.sender && body.is_none()) {
            return Err(
                "the approved response needs the exact current request body; sync and review again"
                    .into(),
            );
        }
        if sync_pass::read(snap.root, &snap.root.join(&path))?
            .as_deref()
            .map(|text| Revision::of(text.as_bytes()))
            != Some(expected.clone())
        {
            return Err("remote REQ document changed; review it again".into());
        }
        snap.verify_pins()?;
        let value = serde_json::to_string(&(expected, body)).map_err(|e| e.to_string())?;
        save(&self.key(scope, snap, &path)?, &value)
    }
}

fn review_binding(
    scope: &Scope,
    repo_id: i64,
    root: &Path,
    branch: &str,
    auth: &Credentials,
) -> Result<Revision, String> {
    let exact = serde_json::to_vec(&(scope, repo_id, root, branch, &auth.login, &auth.epoch))
        .map_err(|err| err.to_string())?;
    Ok(Revision::of(&exact))
}

/// A review display is not authorization. Read the exact checkout bytes,
/// and, for replies, the committed request they are answering.
pub(super) fn public_candidate(
    git: &GitBinary,
    root: &Path,
    scope: &Scope,
    name: &ReqName,
    repo_id: i64,
    auth: &Credentials,
) -> Result<Option<(String, Revision, PublicReview)>, String> {
    let path = scope.public_path(name)?;
    let Some(text) = sync_pass::read(root, &root.join(&path))? else {
        return Ok(None);
    };
    let committed = git_sync::show_file_capped(git, root, "HEAD", &path, CAP)?;
    if let Some(committed) = committed {
        if committed == text.as_bytes()
            || git_sync::run_ok(
                git,
                root,
                &[
                    "--literal-pathspecs",
                    "diff",
                    "--name-only",
                    "HEAD",
                    "--",
                    &path,
                ],
            )?
            .stdout
            .is_empty()
        {
            return Ok(None);
        }
    }
    let body = match scope.body_path(&path) {
        Some(body) => {
            let Some(bytes) = git_sync::show_file_capped(git, root, "HEAD", &body, CAP)? else {
                return Ok(None);
            };
            Some(Revision::of(&bytes))
        }
        None => None,
    };
    let Some(branch) = crate::git_ops::current_branch(git, root)? else {
        return Ok(None);
    };
    Ok(Some((
        path,
        Revision::of(text.as_bytes()),
        PublicReview {
            generation: scope.consent,
            body,
            binding: review_binding(scope, repo_id, root, &branch, auth)?,
        },
    )))
}

/// Author files only against their exact checkout base. Remote changes
/// win by file clock; unchanged/absent local text is not a new event.
/// Owner-only replicas are read solely from the owner ref.
pub(super) fn sync_scope(
    scope: &Scope,
    snap: &Snapshot<'_>,
    fence: &WorktreeFence,
    public: Option<&PublicAuthor<'_>>,
    spawn: &mut crate::git_sync::PushSpawn<'_>,
    adopt: impl FnOnce(&str, &str, &[u8]) -> Result<(), String>,
) -> Result<bool, String> {
    let dir = scope.dir()?;
    let local_dir = snap.root.join(&dir);
    let mut names = BTreeSet::new();
    let mut collect = |path: String| -> Result<(), String> {
        if scope.path_kind(&path)?.is_some() {
            names.insert(path);
        }
        Ok(())
    };
    if sync_pass::safe_dirs(snap.root, &local_dir, false)? {
        for file in std::fs::read_dir(&local_dir).map_err(|e| e.to_string())? {
            let file = file.map_err(|e| e.to_string())?;
            if file.file_name() == ".git" {
                return Err("remote REQ lane contains Git control metadata".into());
            }
            if let Some(name) = file.file_name().to_str() {
                collect(format!("{dir}/{name}"))?;
            }
        }
    }
    for rev in std::iter::once(&snap.head).chain(snap.tips.values()) {
        for path in snap.paths(rev, &dir)? {
            collect(path)?;
        }
    }
    let mut changes = Vec::new();
    let mut proof = Vec::new();
    let mut draft = None;
    for path in names {
        let kind = scope
            .path_kind(&path)?
            .ok_or("invalid remote REQ managed file")?;
        snap.unstaged(&path)?;
        let own = snap.pair(snap.own_tip(), &path, CAP)?;
        let mut winner = if scope.authored(kind) || snap.is_owner() {
            own.clone()
        } else {
            snap.pair(snap.owner_tip(), &path, CAP)?
        };
        if scope.authored(kind) {
            for tip in snap
                .tips
                .iter()
                .filter_map(|(branch, tip)| (snap.is_owner() || branch == &snap.dev).then_some(tip))
            {
                let pair = snap.pair(tip, &path, CAP)?;
                if pair.newer_than(&winner) {
                    if let Some(text) = pair.text.as_deref().filter(|_| scope.is_public()) {
                        let body = scope.body_path(&path);
                        if (matches!(kind, Artifact::Marker)
                            && !scope.public_marker(snap, tip, &path, text)?)
                            || (!scope.sender && scope.author_body(snap, tip, &path)?.is_none())
                            || !snap.authored_at(
                                tip,
                                &path,
                                CAP,
                                scope.generation(),
                                body.as_deref(),
                            )?
                        {
                            continue;
                        }
                    }
                    winner = pair;
                }
            }
        }
        let mut local = sync_pass::read(snap.root, &snap.root.join(&path))?.map(String::into_bytes);
        let base = snap.pair(&snap.head, &path, CAP)?;
        if local.is_some() && base.text.is_some() && local != base.text && snap.clean_path(&path)? {
            local.clone_from(&base.text);
        }
        let authored = scope.authored(kind);
        if authored
            && snap.head != snap.own_tip()
            && !winner.newer_than(&own)
            && own.text.is_some()
            && local == own.text
            && local != base.text
        {
            // Recover an interrupted checkout install from verified Git
            // content. This is not a new edit or an exchange publication.
            let bytes = own.text.as_deref().expect("checked present draft");
            return adopt(snap.own_tip(), &path, bytes).map(|()| true);
        }
        // A pending local disclosure must not stall the opposite lane,
        // nor prevent the owner from forwarding an independently proved
        // enrolled revision without touching the owner's checkout.
        if authored
            && scope.is_public()
            && local != base.text
            && (!snap.is_owner() || !winner.newer_than(&own))
        {
            if let Some(bytes) = local.as_deref() {
                let allowed = if matches!(kind, Artifact::Marker) {
                    scope.public_marker(snap, snap.own_tip(), &path, bytes)?
                } else {
                    public
                        .ok_or("missing authenticated public remote REQ author")?
                        .allows(scope, snap, &path, bytes)?
                };
                if !allowed {
                    continue;
                }
            }
        }
        if authored && snap.head == snap.own_tip() && !winner.newer_than(&own) && local != own.text
        {
            if local
                .as_deref()
                .is_some_and(|bytes| !fence.allows(&path, bytes))
            {
                continue;
            }
            draft = local.clone().map(|bytes| (path.clone(), bytes));
            snap.changes(&path, &own, Some(local), &mut changes)?;
            proof.push(path);
        } else if winner.clock.is_some() && winner.clock != own.clock {
            // Do not clobber an unstaged author edit while adopting a newer
            // value. The checkout is not updated by the detached commit.
            if !snap.is_owner() && local != base.text {
                return Err(format!("{path}: remote REQ checkout has independent edits"));
            }
            snap.changes(&path, &winner, None, &mut changes)?;
            proof.push(path);
        } else if !snap.is_owner() && authored && local != base.text {
            return Err(format!(
                "{path}: sync the enrolled checkout before publishing its draft"
            ));
        }
        // The chronology's detached proof is intentionally a single exact
        // document and its journal. Another file is handled on the next pass.
        if !changes.is_empty() {
            break;
        }
    }
    let consent = draft.as_ref().and_then(|_| scope.generation());
    let Some(next) = snap.publish(&changes, proof, consent, spawn)? else {
        return Ok(false);
    };
    if let Some((path, bytes)) = draft {
        adopt(&next, &path, &bytes)?;
    }
    Ok(true)
}

pub(super) fn participant_pass(
    db: &AppDb,
    git: &GitBinary,
    project_id: i64,
    auth: &Credentials,
) -> Vec<String> {
    let Ok(repos) = db.list_repos_by_project(Some(project_id)) else {
        return Vec::new();
    };
    repos
        .iter()
        .filter_map(|repo| {
            let state = db.get_shared_state(repo.id).ok()?;
            if state.shared_role.as_deref() != Some("contributor")
                || repo.role.as_deref() != Some("server")
            {
                return None;
            }
            let root = Path::new(repo.local_path.as_deref()?);
            let guard = shared::specs_policy_guard(repo.id);
            let _lock = guard.lock().unwrap();
            participant(db, git, repo, root, auth).err()
        })
        .collect()
}

fn participant(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    auth: &Credentials,
) -> Result<(), String> {
    if !auth.ready() {
        return Ok(());
    }
    // Phase A already fetched the owner ref. Don't make ordinary shared
    // repos with no installed lane depend on REQ evidence or compact proof.
    let Some(dev) =
        crate::sync::shared_structure::read_shared_import(db, repo.id).pinned_dev_branch
    else {
        return Ok(());
    };
    let Some(tip) = crate::git_sync::rev_parse(git, root, &format!("refs/remotes/origin/{dev}"))?
    else {
        return Ok(());
    };
    let out = crate::git_sync::run_ok(
        git,
        root,
        &["--literal-pathspecs", "ls-tree", "-z", &tip, "--", CONTROL],
    )?;
    if out.stdout.is_empty() {
        return Ok(());
    }
    let snap = Snapshot::fetch(db, git, repo, root, &auth.login)?;
    if snap.is_owner() {
        return Err("owner is not a remote REQ participant".into());
    }
    for path in snap.paths(snap.owner_tip(), CONTROL)? {
        let Some(scope) = read_scope(repo, &path, || {
            snap.read_blob(snap.owner_tip(), &path, 8192)
        })?
        else {
            continue;
        };
        if !scope.active {
            continue;
        }
        let (key, ticket, account_id) = participant_ticket(db, &snap, repo, &scope, auth)?;
        if let Some(link) = scope.public_link() {
            registration::canonical(db, git, &link)?;
            sync_pass::safe_dirs(root, &root.join(scope.dir()?), true)?;
        }
        let worktree = scope.worktree_fence(db, repo.id, root, |fence_key, value| {
            with_authority(db, auth, Some((&key, &ticket)), true, |conn, _| {
                check_participant(conn, repo)?;
                save_worktree_fence(conn, fence_key, value)
            })
        })?;
        let fence = |effect: &mut dyn FnMut() -> Result<(), String>| {
            with_authority(db, auth, Some((&key, &ticket)), false, |conn, _| {
                check_participant(conn, repo)?;
                effect()
            })
        };
        let mut spawn = |cmd: &mut Command| {
            let mut child = None;
            fence(&mut || {
                child = Some(cmd.spawn().map_err(|e| e.to_string())?);
                Ok(())
            })?;
            child.ok_or_else(|| "missing spawned shared REQ push".into())
        };
        let public = scope.is_public().then_some(PublicAuthor {
            db,
            auth,
            repo_id: repo.id,
            account_id,
        });
        if sync_scope(
            &scope,
            &snap,
            &worktree,
            public.as_ref(),
            &mut spawn,
            |next, path, bytes| fence(&mut || snap.adopt_draft(next, path, bytes)),
        )? {
            break;
        }
    }
    Ok(())
}

fn read_scope(
    repo: &Repository,
    path: &str,
    read: impl FnOnce() -> Result<Option<Vec<u8>>, String>,
) -> Result<Option<Scope>, String> {
    if !path
        .strip_prefix(&format!("{CONTROL}/"))
        .and_then(|file| file.strip_suffix(".json"))
        .is_some_and(valid_key)
    {
        return Ok(None);
    }
    let Some(bytes) = read()? else {
        return Ok(None);
    };
    let scope: Scope = serde_json::from_slice(&bytes).map_err(|e| format!("{path}: {e}"))?;
    scope.valid_for(repo, path)?;
    Ok(Some(scope))
}

fn valid_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn check_participant(conn: &Connection, repo: &Repository) -> Result<(), String> {
    let current: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM repositories WHERE id=?1 AND project_id IS ?2
          AND role='server' AND shared_role='contributor'
          AND local_path=?3 AND github_name=?4 COLLATE NOCASE AND github_id IS ?5)",
            rusqlite::params![
                repo.id,
                repo.project_id,
                repo.local_path,
                repo.github_name,
                repo.github_id
            ],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if !current {
        return Err("remote REQ participant checkout registration changed".into());
    }
    Ok(())
}

const PUBLIC_PARTICIPANT: &str = "shared-public:";

pub(super) fn is_participant_route(id: &str) -> bool {
    id.starts_with(PUBLIC_PARTICIPANT)
}

pub(super) fn approve_participant(
    db: &AppDb,
    git: &GitBinary,
    project_id: i64,
    id: &str,
    filename: &str,
    sender: &str,
    expected: Revision,
    review: &PublicReview,
) -> Result<(), String> {
    let (repo_id, route) = id
        .strip_prefix(PUBLIC_PARTICIPANT)
        .and_then(|s| s.split_once(':'))
        .filter(|(_, key)| valid_key(key))
        .ok_or("invalid public participant REQ route")?;
    let repo = db
        .get_repository(
            repo_id
                .parse()
                .map_err(|_| "invalid public participant REQ repository")?,
        )
        .map_err(db_error)?;
    if repo.project_id != Some(project_id) {
        return Err("the public participant REQ route belongs to another project".into());
    }
    let policy = shared::specs_policy_guard(repo.id);
    let _lock = policy.lock().unwrap();
    let auth = {
        let conn = db.conn.lock().unwrap();
        check_participant(&conn, &repo)?;
        credentials(&conn)?
    };
    if !auth.ready() {
        return Err("authenticate to approve public REQ disclosure".into());
    }
    let root = Path::new(
        repo.local_path
            .as_deref()
            .ok_or("participant checkout no longer exists")?,
    );
    let snap = Snapshot::fetch(db, git, &repo, root, &auth.login)?;
    if snap.is_owner() {
        return Err("use the enrolled participant checkout to approve this draft".into());
    }
    let path = format!("{CONTROL}/{route}.json");
    let scope = read_scope(&repo, &path, || {
        snap.read_blob(snap.owner_tip(), &path, 8192)
    })?
    .filter(|s| {
        s.active && s.consent == review.generation && s.binding.writer_repo(Side::Sender) == sender
    })
    .ok_or("the exact public participant route changed or was revoked; review again")?;
    let link = scope
        .public_link()
        .ok_or("the enrolled REQ route is not public")?;
    let (key, ticket, account_id) = participant_ticket(db, &snap, &repo, &scope, &auth)?;
    registration::canonical(db, git, &link)?;
    let name = ReqName::new(filename).map_err(|e| e.to_string())?;
    PublicAuthor {
        db,
        auth: &auth,
        repo_id: repo.id,
        account_id,
    }
    .approve(&scope, &snap, &name, expected, review, |setting, value| {
        with_authority(db, &auth, Some((&key, &ticket)), true, |conn, _| {
            check_participant(conn, &repo)?;
            put_setting(conn, setting, value)
        })
    })
}

/// UI-only discovery from the last fetched owner ref. No permissions or
/// evidence are inferred here; approval refetches and proves the descriptor.
pub(super) fn participant_statuses(
    db: &AppDb,
    git: &GitBinary,
    project_id: i64,
) -> Result<Vec<sync_pass::RouteStatus>, String> {
    let auth = credentials(&db.conn.lock().unwrap())?;
    if !auth.ready() {
        return Ok(Vec::new());
    }
    let mut routes = Vec::new();
    for repo in db
        .list_repos_by_project(Some(project_id))
        .map_err(db_error)?
    {
        if repo.role.as_deref() != Some("server")
            || db
                .get_shared_state(repo.id)
                .map_err(db_error)?
                .shared_role
                .as_deref()
                != Some("contributor")
        {
            continue;
        }
        let Some(root) = repo.local_path.as_deref().map(Path::new) else {
            continue;
        };
        let Some(dev) =
            crate::sync::shared_structure::read_shared_import(db, repo.id).pinned_dev_branch
        else {
            continue;
        };
        let Ok(Some(tip)) = git_sync::rev_parse(git, root, &format!("refs/remotes/origin/{dev}"))
        else {
            continue;
        };
        let listing = git_sync::run_ok(
            git,
            root,
            &[
                "--literal-pathspecs",
                "ls-tree",
                "-r",
                "-z",
                "--name-only",
                &tip,
                "--",
                CONTROL,
            ],
        )?;
        for path in listing
            .stdout
            .split(|b| *b == 0)
            .filter_map(|p| std::str::from_utf8(p).ok())
            .filter(|p| !p.is_empty())
        {
            let Ok(Some(scope)) = read_scope(&repo, path, || {
                git_sync::show_file_capped(git, root, &tip, path, 8192)
            }) else {
                continue;
            };
            let Some(link) = scope.public_link().filter(|_| scope.active) else {
                continue;
            };
            let dir = scope.dir()?;
            let mut requests = Vec::new();
            for name in sync_pass::list_names(root, &root.join(&dir)).unwrap_or_default() {
                let Ok(Some((path, revision, review))) =
                    public_candidate(git, root, &scope, &name, repo.id, &auth)
                else {
                    continue;
                };
                requests.push(sync_pass::RequestStatus {
                    filename: name.as_str().into(),
                    sender: scope.binding.writer_repo(Side::Sender).into(),
                    recipient: scope.binding.writer_repo(Side::Recipient).into(),
                    revision: None,
                    closing: false,
                    responded: false,
                    public_candidate: Some(revision),
                    public_path: Some(path),
                    public_review: Some(review),
                });
            }
            routes.push(sync_pass::RouteStatus {
                id: format!("{PUBLIC_PARTICIPANT}{}:{}", repo.id, scope.key()?),
                writer: scope.binding.writer_repo(scope.side()).into(),
                server: link.server,
                microservice: link.microservice,
                outbox: if scope.sender {
                    dir.clone()
                } else {
                    String::new()
                },
                inbox: if !scope.sender { dir } else { String::new() },
                status: String::new(),
                revoked: false,
                participant: true,
                requests,
            });
        }
    }
    Ok(routes)
}

fn participant_ticket(
    db: &AppDb,
    snap: &Snapshot<'_>,
    repo: &Repository,
    scope: &Scope,
    auth: &Credentials,
) -> Result<(String, Ticket, i64), String> {
    let slug = repo
        .github_name
        .as_ref()
        .ok_or("missing participant writer slug")?;
    let id = repo
        .github_id
        .ok_or("missing participant writer repository ID")?;
    // Preserve the private same-writer proof. A public descriptor needs a
    // distinct exact ticket for its owner-published route and generation.
    let link = scope.public_link();
    let mut key = format!("participant:{}:{}:{id}", repo.id, snap.branch);
    if link.is_some() {
        let digest = Revision::of(&serde_json::to_vec(scope).map_err(|e| e.to_string())?);
        key.push_str(&format!(":{}", String::from(digest)));
    }
    let mut runtime = db.remote_req.0.lock().unwrap();
    if runtime
        .get(&key)
        .is_some_and(|probe| probe.credentials != *auth || probe.issued.elapsed() >= FRESH)
    {
        runtime.remove(&key);
    }
    let probe = runtime.entry(key.clone()).or_insert_with(|| Probe {
        anchor: scope.binding.anchor().clone(),
        req: EvidenceRequest {
            request_id: Uuid::new_v4(),
            account: auth.login.clone(),
            project_id: repo.project_id.unwrap_or_default(),
            destination: slug.clone(),
            repos: link.as_ref().map(Link::repos).unwrap_or_else(|| {
                vec![RepoIdentity {
                    full_name: slug.clone(),
                    github_id: Some(id),
                }]
            }),
            private_anchor_review: None,
        },
        credentials: auth.clone(),
        issued: Instant::now(),
        submitted: None,
        review: None,
    });
    let facts = probe
        .submitted
        .as_ref()
        .map(|(_, facts)| facts)
        .ok_or("awaiting fresh GitHub evidence for the enrolled REQ writer repo")?;
    let account = if let Some(link) = &link {
        let account = registration::verified_repos(link, &auth.login, facts)?;
        if !facts
            .repos
            .iter()
            .all(|r| r.visibility == Visibility::Public)
        {
            return Err("shared remote REQ public scope requires a verified public anchor and both public endpoints".into());
        }
        account
    } else {
        let Some(account) = facts
            .account
            .as_ref()
            .filter(|a| a.id > 0 && a.login.eq_ignore_ascii_case(&auth.login))
            .filter(|_| {
                matches!(facts.repos.as_slice(), [fact] if fact.github_id == id
            && fact.full_name.eq_ignore_ascii_case(slug) && fact.visibility == Visibility::Private)
            })
        else {
            return Err(
                "shared remote REQ participant account or writer audience is unverified".into(),
            );
        };
        account.id
    };
    Ok((key, probe.ticket(), account))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_req_renewal_transitions_and_worktree_baseline() {
        let link = super::super::tests::fixture_link();
        let original: Scope = serde_json::from_value(serde_json::json!({
            "binding": {
                "anchor": link.anchor,
                "endpoints": link.route(false),
                "sender_writer": { "repo": link.server, "github_id": 11, "full_ref": "refs/heads/sdh/req-exchange" },
                "recipient_writer": { "repo": link.microservice, "github_id": 21, "full_ref": "refs/heads/sdh/req-exchange" }
            },
            "sender": true,
            "active": true,
            "consent": Uuid::new_v4()
        })).unwrap();
        original.binding.validate().unwrap();
        let mut revoked = original.clone();
        revoked.active = false;
        revoked.consent = Uuid::new_v4();
        let mut renewed = original.clone();
        renewed.renewed = true;
        renewed.consent = Uuid::new_v4();
        assert!(revoked.may_replace(&original));
        assert!(renewed.may_replace(&revoked));
        assert!(!renewed.may_replace(&original));
        assert!(!original.may_replace(&revoked));
        let mut wrong_side = renewed.clone();
        wrong_side.sender = false;
        assert!(!wrong_side.may_replace(&revoked));

        let tmp = tempfile::tempdir().unwrap();
        let checkout = tmp.path();
        let dir = renewed.dir().unwrap();
        let stale = format!("{dir}/REQ-1_old.md");
        let marker = format!("{dir}/REQ-1_old.impl.md");
        let response = format!("{dir}/REQ-1_old.response.md");
        std::fs::create_dir_all(checkout.join(dir)).unwrap();
        for path in [&stale, &marker, &response] {
            std::fs::write(checkout.join(path), b"existing bytes").unwrap();
        }
        let file = checkout.join("install.sqlite");
        let capture = |db: &AppDb| {
            renewed
                .worktree_fence(db, 42, checkout, |key, value| {
                    save_worktree_fence(&db.conn.lock().unwrap(), key, value)
                })
                .unwrap()
        };
        let db = AppDb::new(file.clone()).unwrap();
        let fence = capture(&db);
        assert!(!fence.allows(&stale, b"existing bytes"));
        assert!(!fence.allows(&marker, b"existing bytes"));
        assert!(fence.allows(&response, b"existing bytes")); // not authored on sender
        assert_eq!(
            std::fs::read(checkout.join(&stale)).unwrap(),
            b"existing bytes"
        );
        drop(db);
        std::fs::write(checkout.join(&stale), b"new authored bytes").unwrap();
        let db = AppDb::new(file).unwrap();
        let fence = capture(&db);
        assert!(!fence.allows(&stale, b"existing bytes"));
        assert!(fence.allows(&stale, b"new authored bytes"));
        assert!(!fence.allows(&marker, b"existing bytes"));
    }

    #[test]
    fn withdrawal_covers_only_the_matching_live_generation() {
        let live = Uuid::new_v4();
        let newer = Uuid::new_v4();
        // The withdrawal's own descriptor is deactivated...
        assert_eq!(withdrawal_decision(live, Some(live)), Withdrawal::Covers);
        // ...a newer activation is outside the stale withdrawal...
        assert_eq!(
            withdrawal_decision(newer, Some(live)),
            Withdrawal::ForeignGeneration
        );
        // ...and a legacy row without preserved evidence can attribute the
        // live descriptor to neither grant: deactivating could retire a
        // sibling's renewal, completing could strand the withdrawal's own
        // control, so the cleanup must surface as unresolved.
        assert_eq!(
            withdrawal_decision(live, None),
            Withdrawal::Unattributed
        );
        assert_eq!(
            withdrawal_decision(newer, None),
            Withdrawal::Unattributed
        );
    }
}
