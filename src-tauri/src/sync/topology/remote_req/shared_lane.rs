//! The shared writer's owner publishes the binding on its already enrolled
//! owner ref. A contributor only needs access to that same repository, and
//! publishes to their own enrolled ref; they never become an exchange writer.
use super::*;
use crate::git_sync;
use crate::sync::shared::{
    self,
    req_lanes::{retirement_path, Snapshot, CONTROL, DOCS},
};
use crate::sync::topology::exchange::Audience;
use std::{collections::BTreeSet, path::Path, process::Command};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    binding: Binding,
    sender: bool,
    consent: Uuid,
    active: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    renewed: bool,
    // Every generation of this binding retired so far, carried forward by
    // each activation so the memory survives renewals. Pure fencing
    // evidence: random consent UUIDs disclose no topology. Skipped in the
    // wire comparison — it is cumulative evidence, not lane identity.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    retired: BTreeSet<Uuid>,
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
            retired: BTreeSet::new(),
            public,
        }
    }

    pub fn is_public(&self) -> bool {
        self.public.is_some()
    }

    pub fn generation(&self) -> Option<Uuid> {
        (self.renewed || self.is_public()).then_some(self.consent)
    }

    /// Retirement evidence can grow during the same installation. A private
    /// descriptor may also require fresh authorship when setup reused a lane.
    fn matches_installation(&self, expected: &Self) -> bool {
        self.binding == expected.binding
            && self.sender == expected.sender
            && self.consent == expected.consent
            && self.active == expected.active
            && self.public == expected.public
            && (self.renewed == expected.renewed || (!self.is_public() && self.renewed))
    }

    fn activate_after(&mut self, retired: BTreeSet<Uuid>) -> Result<(), String> {
        if !self.may_activate(&retired) {
            return Err("shared remote REQ consent was retired and cannot be reactivated".into());
        }
        // A fresh local registration may reuse a previously installed
        // private lane. Require new authorship on that lane as on renewal.
        self.renewed |= !self.is_public();
        self.retired = retired;
        Ok(())
    }

    /// Activation over retirement evidence is allowed exactly when this
    /// consent was never retired: a fresh first registration of a new
    /// grant passes as freely as an explicit renewal, while a stale
    /// installation re-publishing a retired consent is fenced by the set
    /// regardless of how many renewal generations intervened.
    fn may_activate(&self, retired: &BTreeSet<Uuid>) -> bool {
        self.active && !retired.contains(&self.consent)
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

/// Return the installed scope when it is already visible at the snapshot,
/// or `None` if setup advanced the owner ref and a fresh snapshot is needed.
pub(super) fn setup(
    scope: &Scope,
    snap: &Snapshot<'_>,
    repo: &Repository,
    spawn: &mut crate::git_sync::PushSpawn<'_>,
) -> Result<Option<Scope>, String> {
    if !snap.is_owner() {
        return Err("only the enrolled owner may install a shared REQ lane".into());
    }
    let path = scope.control()?;
    let (scope, needs_publication) = prepare_setup(scope, repo, &path, |path, cap| {
        snap.read_blob(snap.owner_tip(), path, cap)
    })?;
    if !needs_publication {
        return Ok(Some(scope));
    }
    let bytes = serialize_descriptor(&scope, &path)?;
    let content = shared::req_lanes::control_content(snap.git, snap.root, bytes)?;
    snap.publish(
        &[crate::git_sync::FileChange {
            rel_path: path.into(),
            content: Some(content),
        }],
        Vec::new(),
        None,
        spawn,
    )
    .map(|_| None)
}

fn prepare_setup(
    scope: &Scope,
    repo: &Repository,
    path: &str,
    mut read: impl FnMut(&str, u64) -> Result<Option<Vec<u8>>, String>,
) -> Result<(Scope, bool), String> {
    scope.valid_for(repo, path)?;
    let marker = retirement_path(scope.consent, scope.sender);
    if generation_retired(&marker, |marker| {
        read(marker, GENERATION_MARKER.len() as u64)
    })? {
        return Err("shared remote REQ consent was retired and cannot be reactivated".into());
    }
    let mut scope = scope.clone();
    if let Some(bytes) = read(path, CONTROL_CAP)? {
        match parse_control(&bytes, path)? {
            Control::Retirement(retired) => {
                scope.activate_after(retired)?;
            }
            Control::Descriptor(old) => {
                old.valid_for(repo, path)?;
                if old.binding != scope.binding || old.sender != scope.sender {
                    return Err(
                        "existing shared remote REQ lane has a different consent or binding"
                            .into(),
                    );
                }
                if old.active {
                    // An active consent is never overwritten: the same lane
                    // is already installed, anything else is a conflict.
                    if old.matches_installation(&scope) {
                        return Ok((old, false));
                    }
                    return Err(
                        "existing shared remote REQ lane has a different consent or binding"
                            .into(),
                    );
                }
                // A legacy inactive descriptor retires exactly its own
                // generation; nothing else is recoverable from it.
                let mut retired = old.retired.clone();
                retired.insert(old.consent);
                scope.activate_after(retired)?;
            }
        }
    } else if !scope.active {
        return Err("cannot install an inactive shared remote REQ lane".into());
    }
    Ok((scope, true))
}

/// The cumulative opaque retirement record. The control path is keyed by
/// the ordered endpoint pair, and retirement is scoped by consent UUID, so
/// the file carries nothing but random consent UUIDs: no peer identity,
/// no anchor identity, no topology. Every activation reads this evidence
/// and carries it forward inside the descriptor, so the memory survives
/// arbitrarily many renewal generations.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    format: u32,
    retired: BTreeSet<Uuid>,
}

/// Generations one binding can retire before the evidence file itself
/// needs operator attention. Far beyond any realistic revocation churn;
/// the cap exists so the control file stays small and a corrupt writer
/// cannot grow it without bound.
const RETIREMENT_CAP: usize = 256;
// A full set alone takes nearly 10 KiB. Reserve space for its descriptor
// as well, and validate the limit on writes as well as reads.
const CONTROL_CAP: u64 = 32 * 1024;
const GENERATION_MARKER: &[u8] = br#"{"format":1}"#;

fn generation_retired(
    path: &str,
    read: impl FnOnce(&str) -> Result<Option<Vec<u8>>, String>,
) -> Result<bool, String> {
    match read(path)?.as_deref() {
        None => Ok(false),
        Some(bytes) if bytes == GENERATION_MARKER => Ok(true),
        Some(_) => Err(format!(
            "{path}: invalid shared remote REQ generation retirement"
        )),
    }
}

enum Control {
    Descriptor(Scope),
    Retirement(BTreeSet<Uuid>),
}

fn parse_control(bytes: &[u8], path: &str) -> Result<Control, String> {
    if let Ok(retirement) = serde_json::from_slice::<Retirement>(bytes) {
        if retirement.format != 1
            || retirement.retired.is_empty()
            || retirement.retired.len() > RETIREMENT_CAP
        {
            return Err(format!("{path}: invalid remote REQ retirement record"));
        }
        return Ok(Control::Retirement(retirement.retired));
    }
    let scope: Scope = serde_json::from_slice(bytes).map_err(|err| format!("{path}: {err}"))?;
    if scope.retired.len() > RETIREMENT_CAP
        || (scope.active && scope.retired.contains(&scope.consent))
    {
        return Err(format!("{path}: invalid remote REQ retirement evidence"));
    }
    Ok(Control::Descriptor(scope))
}

fn serialize_retirement(retired: &BTreeSet<Uuid>, path: &str) -> Result<Vec<u8>, String> {
    serialize_control(
        &Retirement {
            format: 1,
            retired: retired.clone(),
        },
        retired.len(),
        path,
    )
}

fn serialize_descriptor(scope: &Scope, path: &str) -> Result<Vec<u8>, String> {
    // Reserve room for the live generation so it can always be revoked.
    serialize_control(scope, scope.retired.len() + usize::from(scope.active), path)
}

fn serialize_control(
    value: &impl Serialize,
    retired: usize,
    path: &str,
) -> Result<Vec<u8>, String> {
    if retired > RETIREMENT_CAP {
        return Err(format!(
            "{path}: remote REQ retirement evidence exceeds the format cap"
        ));
    }
    let bytes = serde_json::to_vec(value).map_err(|err| err.to_string())?;
    if bytes.len() as u64 > CONTROL_CAP {
        return Err(format!("{path}: remote REQ control exceeds the byte limit"));
    }
    Ok(bytes)
}

/// Retirement evidence accumulated from whatever currently occupies the
/// control path. A live descriptor contributes only what it carries
/// forward; a legacy inactive one retires its own generation on top.
fn retired_of(control: &Control) -> BTreeSet<Uuid> {
    match control {
        Control::Retirement(retired) => retired.clone(),
        Control::Descriptor(scope) if !scope.active => {
            let mut retired = scope.retired.clone();
            retired.insert(scope.consent);
            retired
        }
        Control::Descriptor(scope) => scope.retired.clone(),
    }
}

/// Revocation-mode source withdrawal through the light owner authority.
/// Completion requires durable, generation-specific retirement evidence
/// on the owner ref itself — the same serialization domain the creation
/// uses — so an in-flight first setup of the exact withdrawn generation
/// lease-serializes against the retirement and loses whichever order the
/// pushes land. When the control was never published, the retirement marker
/// uses a hash of the random consent generation and writer direction as
/// its path. Previously published paths retain cumulative evidence.
pub(super) fn deactivate(
    scope: &Scope,
    withdrawn_generation: Option<uuid::Uuid>,
    owner: &mut crate::sync::shared::req_lanes::OwnerRef<'_>,
    repo: &Repository,
    spawn: &mut crate::git_sync::PushSpawn<'_>,
) -> Result<(), String> {
    let withdrawn = withdrawn_generation
        .filter(|generation| !generation.is_nil())
        .ok_or("shared remote REQ control cleanup is unresolved: the withdrawal lacks generation attribution")?;
    let path = scope.control()?;
    scope.valid_for(repo, &path)?;
    let marker = retirement_path(withdrawn, scope.sender);
    let marker_retired = || {
        generation_retired(&marker, |marker| {
            owner.read_blob(marker, GENERATION_MARKER.len() as u64)
        })
    };
    let Some(bytes) = owner.read_blob(&path, CONTROL_CAP)? else {
        if marker_retired()? {
            return Ok(());
        }
        return owner.publish_control(&marker, GENERATION_MARKER.to_vec(), spawn);
    };
    let control = parse_control(&bytes, &path)?;
    let mut retired = retired_of(&control);
    if let Control::Descriptor(mut old) = control {
        old.valid_for(repo, &path)?;
        if old.binding != scope.binding || old.sender != scope.sender {
            return Err("shared remote REQ control names a different consent or binding".into());
        }
        // A live descriptor of a different generation can remain active.
        // Carry the withdrawn generation forward to fence its later setup.
        if old.active && old.consent != withdrawn {
            if !retired.insert(withdrawn) || marker_retired()? {
                return Ok(());
            }
            old.retired = retired;
            return owner.publish_control(&path, serialize_descriptor(&old, &path)?, spawn);
        }
    } else if retired.contains(&withdrawn) || marker_retired()? {
        return Ok(());
    }
    retired.insert(withdrawn);
    owner.publish_control(&path, serialize_retirement(&retired, &path)?, spawn)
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

pub(super) fn require_installed(scope: &Scope, snap: &Snapshot<'_>) -> Result<Scope, String> {
    let path = scope.control()?;
    let bytes = snap
        .read_blob(snap.owner_tip(), &path, CONTROL_CAP)?
        .ok_or("shared remote REQ binding has not been published")?;
    let Control::Descriptor(current) = parse_control(&bytes, &path)? else {
        return Err("shared remote REQ binding changed or is unavailable".into());
    };
    if !snap.is_owner() || !current.matches_installation(scope) || !scope.active {
        return Err("shared remote REQ binding changed or is unavailable".into());
    }
    Ok(current)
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
    let mut lane = scope.clone();
    lane.retired.clear();
    let exact = serde_json::to_vec(&(&lane, repo_id, root, branch, &auth.login, &auth.epoch))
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
                    } else if pair.text.is_some()
                        && scope.renewed
                        && !snap.authored_at(tip, &path, CAP, scope.generation(), None)?
                    {
                        continue;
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
            let mut lanes = BTreeSet::new();
            let result = participant(db, git, repo, root, auth, &mut lanes);
            // A failure before the lanes were read says nothing about them.
            if result.is_ok() || !lanes.is_empty() {
                let mut runtime = db.remote_req.0.lock().unwrap();
                runtime.retain(|key, p| p.participant != Some(repo.id) || lanes.contains(key));
            }
            let e = result.err()?;
            Some(format!("{}: {e}", repo.github_name.as_deref()?))
        })
        .collect()
}

fn participant(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    auth: &Credentials,
    lanes: &mut BTreeSet<String>,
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
    let git = &git_sync::github::for_repo(git, db, repo, &auth.login);
    let snap = Snapshot::fetch(db, git, repo, root, &auth.login)?;
    if snap.is_owner() {
        return Err("owner is not a remote REQ participant".into());
    }
    // Ask about every active lane before the first one can stop the pass: one
    // round of evidence then serves them all. A broken descriptor stops only
    // the lanes after it.
    let mut scopes = Vec::new();
    let mut broken = Ok(());
    for path in snap.paths(snap.owner_tip(), CONTROL)? {
        match read_scope(repo, &path, || {
            snap.read_blob(snap.owner_tip(), &path, CONTROL_CAP)
        }) {
            Ok(Some(scope)) if scope.active => scopes.push(scope),
            Ok(_) => {}
            Err(e) => {
                broken = Err(e);
                break;
            }
        }
    }
    {
        let mut runtime = db.remote_req.0.lock().unwrap();
        for scope in &scopes {
            lanes.insert(participant_probe(&mut runtime, &snap.branch, repo, scope, auth)?.0);
        }
    }
    for scope in scopes {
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
            return Ok(());
        }
    }
    broken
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
    match parse_control(&bytes, path)? {
        Control::Retirement(_) => Ok(None),
        Control::Descriptor(scope) => {
            scope.valid_for(repo, path)?;
            Ok(Some(scope))
        }
    }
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

/// Whether the checkout a probe was issued for is still an enrolled
/// participant of the same writer.
pub(super) fn still_enrolled(
    conn: &Connection,
    repo_id: i64,
    req: &EvidenceRequest,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM repositories WHERE id=?1 AND project_id=?2
          AND role='server' AND shared_role='contributor'
          AND github_name=?3 COLLATE NOCASE)",
        rusqlite::params![repo_id, req.project_id, req.destination],
        |r| r.get(0),
    )
    .map_err(db_error)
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
    let git = &git_sync::github::for_repo(git, db, &repo, &auth.login);
    let snap = Snapshot::fetch(db, git, &repo, root, &auth.login)?;
    if snap.is_owner() {
        return Err("use the enrolled participant checkout to approve this draft".into());
    }
    let path = format!("{CONTROL}/{route}.json");
    let scope = read_scope(&repo, &path, || {
        snap.read_blob(snap.owner_tip(), &path, CONTROL_CAP)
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
                git_sync::show_file_capped(git, root, &tip, path, CONTROL_CAP)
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

/// The current probe of one participant lane, issued on first use.
fn participant_probe<'a>(
    runtime: &'a mut BTreeMap<String, Probe>,
    branch: &str,
    repo: &Repository,
    scope: &Scope,
    auth: &Credentials,
) -> Result<(String, &'a Probe), String> {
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
    let mut key = format!("participant:{}:{branch}:{id}", repo.id);
    if link.is_some() {
        let digest = Revision::of(&serde_json::to_vec(scope).map_err(|e| e.to_string())?);
        key.push_str(&format!(":{}", String::from(digest)));
    }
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
        participant: Some(repo.id),
    });
    Ok((key, probe))
}

fn participant_ticket(
    db: &AppDb,
    snap: &Snapshot<'_>,
    repo: &Repository,
    scope: &Scope,
    auth: &Credentials,
) -> Result<(String, Ticket, i64), String> {
    let mut runtime = db.remote_req.0.lock().unwrap();
    let (key, probe) = participant_probe(&mut runtime, &snap.branch, repo, scope, auth)?;
    let link = scope.public_link();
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
                matches!((facts.repos.as_slice(), probe.req.repos.as_slice()), ([fact], [asked])
                    if Some(fact.github_id) == asked.github_id
                        && fact.full_name.eq_ignore_ascii_case(&asked.full_name)
                        && fact.visibility == Visibility::Private)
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

    fn fixture_scope() -> Scope {
        let link = super::super::tests::fixture_link();
        let scope: Scope = serde_json::from_value(serde_json::json!({
            "binding": {
                "anchor": link.anchor,
                "endpoints": link.route(false),
                "sender_writer": { "repo": link.server, "github_id": 11, "full_ref": "refs/heads/sdh/req-exchange" },
                "recipient_writer": { "repo": link.microservice, "github_id": 21, "full_ref": "refs/heads/sdh/req-exchange" }
            },
            "sender": true,
            "active": true,
            "consent": Uuid::new_v4()
        }))
        .unwrap();
        scope.binding.validate().unwrap();
        scope
    }

    #[test]
    fn expired_participant_lanes_are_asked_about_again_until_the_enrollment_ends() {
        let db = AppDb::new(std::path::PathBuf::from(":memory:")).unwrap();
        on_login_change(&db, "helper").unwrap();
        let auth = credentials(&db.conn.lock().unwrap()).unwrap();
        let project = db.create_project("Shared", None, "standard").unwrap().id;
        let id = super::super::tests::add(&db, project, "parentowner/parent-repo", 11, None);
        db.set_shared_role(id, Some("contributor")).unwrap();
        let repo = db.get_repository(id).unwrap();
        let scopes = [false, true].map(|reverse| {
            let mut scope = fixture_scope();
            scope.sender = !reverse;
            scope.public = Some(PublicMetadata {
                format: 1,
                anchor_id: 11,
                reverse,
            });
            scope
        });
        {
            let mut runtime = db.remote_req.0.lock().unwrap();
            for scope in &scopes {
                participant_probe(&mut runtime, "helper-dev", &repo, scope, &auth).unwrap();
            }
        }
        let expire_all = || {
            for probe in db.remote_req.0.lock().unwrap().values_mut() {
                probe.issued = Instant::now().checked_sub(FRESH).unwrap();
            }
        };
        let evidence: Evidence =
            serde_json::from_value(serde_json::json!({ "account": null, "repos": [] })).unwrap();
        let asked = super::super::requests(&db);
        assert_eq!(asked.len(), 2, "one round asks about every lane");
        for req in &asked {
            assert!(submit(&db, req.request_id, &evidence));
        }
        assert!(super::super::requests(&db).is_empty());

        expire_all();
        let renewed = super::super::requests(&db);
        assert_eq!(renewed.len(), 2);
        for req in &renewed {
            assert!(asked.iter().all(|old| old.request_id != req.request_id));
            assert_eq!(req.repos.len(), asked[0].repos.len());
        }
        assert!(!submit(&db, asked[0].request_id, &evidence));
        assert!(submit(&db, renewed[0].request_id, &evidence));

        expire_all();
        db.set_shared_role(id, None).unwrap();
        assert!(super::super::requests(&db).is_empty());
        assert!(db.remote_req.0.lock().unwrap().is_empty());
    }

    #[test]
    fn retirement_record_is_opaque_and_roundtrips() {
        let retired: BTreeSet<Uuid> = [Uuid::new_v4(), Uuid::new_v4()].into_iter().collect();
        let bytes = serialize_retirement(&retired, "x").unwrap();
        // Only UUIDs and the format marker — no binding material.
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(!text.contains("repo") && !text.contains("anchor") && !text.contains("binding"));
        let Control::Retirement(parsed) = parse_control(&bytes, "x").unwrap() else {
            panic!("retirement record must parse as retirement");
        };
        assert_eq!(parsed, retired);
        // A descriptor never parses as retirement and vice versa.
        let scope = fixture_scope();
        let scope_bytes = serde_json::to_vec(&scope).unwrap();
        assert!(matches!(
            parse_control(&scope_bytes, "x").unwrap(),
            Control::Descriptor(_)
        ));
    }

    #[test]
    fn activation_is_fenced_exactly_by_the_retired_set() {
        let mut scope = fixture_scope();
        let retired_consent = scope.consent;
        let set: BTreeSet<Uuid> = [retired_consent].into_iter().collect();
        // The retired consent itself can never be reactivated...
        assert!(!scope.may_activate(&set));
        // ...while a fresh consent of a new grant activates freely —
        // neither a renewal flag nor public approval is needed.
        scope.consent = Uuid::new_v4();
        assert!(scope.may_activate(&set));
        assert!(scope.may_activate(&BTreeSet::new()));
    }

    #[test]
    fn fresh_private_registration_over_retirement_requires_new_authorship() {
        let expected = fixture_scope();
        let old = Uuid::new_v4();
        let mut installed = expected.clone();
        assert_eq!(expected.generation(), None);
        installed.activate_after(BTreeSet::from([old])).unwrap();
        assert!(installed.matches_installation(&expected));
        assert_eq!(installed.generation(), Some(expected.consent));
        assert_eq!(installed.retired, BTreeSet::from([old]));
        assert!(installed.renewed);

        let mut stale = expected;
        stale.consent = old;
        assert!(stale.activate_after(installed.retired.clone()).is_err());
        assert!(!installed.matches_installation(&stale));
    }

    #[test]
    fn lane_identity_ignores_cumulative_evidence() {
        let scope = fixture_scope();
        let mut carried = scope.clone();
        carried.retired.insert(Uuid::new_v4());
        assert!(carried.matches_installation(&scope));
        assert_ne!(scope.retired, carried.retired);
        let mut other = scope.clone();
        other.consent = Uuid::new_v4();
        assert!(!other.matches_installation(&scope));

        let auth = Credentials {
            login: "tester".into(),
            epoch: "ready:test".into(),
        };
        let review =
            |scope: &Scope| review_binding(scope, 1, Path::new("."), "dev", &auth).unwrap();
        assert!(review(&scope) == review(&carried));
        assert!(review(&scope) != review(&other));
    }

    #[test]
    fn retirement_memory_is_carried_forward() {
        // A legacy inactive descriptor retires exactly its own generation...
        let mut legacy = fixture_scope();
        let legacy_consent = legacy.consent;
        legacy.active = false;
        let evidence = retired_of(&Control::Descriptor(legacy));
        assert!(evidence.contains(&legacy_consent));
        // ...an active descriptor contributes only what it carried forward...
        let mut live = fixture_scope();
        let older = Uuid::new_v4();
        live.retired.insert(older);
        let evidence = retired_of(&Control::Descriptor(live.clone()));
        assert!(evidence.contains(&older));
        assert!(!evidence.contains(&live.consent));
        // ...and the opaque record contributes its exact set.
        let set: BTreeSet<Uuid> = [Uuid::new_v4()].into_iter().collect();
        assert_eq!(retired_of(&Control::Retirement(set.clone())), set);
    }

    #[test]
    fn private_req_renewal_worktree_baseline() {
        let renewed = {
            let mut scope = fixture_scope();
            scope
                .activate_after(BTreeSet::from([Uuid::new_v4()]))
                .unwrap();
            scope
        };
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

    // ------------------------------------------------------------------
    // Two-installation integration coverage of source withdrawal against
    // real Git fixtures: the owner ref lives in an isolated local remote,
    // seeded per case, and the final remote tip is inspected byte-for-byte.
    // ------------------------------------------------------------------

    fn owner_git(path: &Path, args: &[&str]) -> String {
        let out = git_sync::run_ok(&GitBinary::new(std::path::PathBuf::from("git")), path, args).unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    struct OwnerFixture {
        _bare: tempfile::TempDir,
        work: tempfile::TempDir,
        bare_path: String,
    }

    fn owner_fixture() -> OwnerFixture {
        let bare = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let bare_path = bare.path().to_str().unwrap().replace('\\', "/");
        owner_git(bare.path(), &["init", "--bare", "-b", "dev"]);
        owner_git(work.path(), &["init", "-b", "dev"]);
        std::fs::write(work.path().join("README.md"), b"fixture").unwrap();
        owner_git(work.path(), &["add", "README.md"]);
        owner_git(
            work.path(),
            &[
                "-c", "user.name=Fixture",
                "-c", "user.email=fixture@example.invalid",
                "-c", "commit.gpgsign=false",
                "commit", "-m", "initial",
            ],
        );
        owner_git(work.path(), &["remote", "add", "origin", &bare_path]);
        owner_git(work.path(), &["push", "-u", "origin", "dev"]);
        OwnerFixture { _bare: bare, work, bare_path }
    }

    impl OwnerFixture {
        fn seed_control(&self, rel: &str, bytes: &[u8]) {
            let full = self.work.path().join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, bytes).unwrap();
            owner_git(self.work.path(), &["add", rel]);
            owner_git(
                self.work.path(),
                &[
                    "-c", "user.name=Fixture",
                    "-c", "user.email=fixture@example.invalid",
                    "-c", "commit.gpgsign=false",
                    "commit", "-m", "seed control",
                ],
            );
            owner_git(self.work.path(), &["push", "origin", "dev"]);
        }

        fn tip(&self) -> String {
            owner_git(self.work.path(), &["rev-parse", "refs/remotes/origin/dev"])
        }

        fn owner<'a>(&'a self, git: &'a GitBinary, tip: &str) -> crate::sync::shared::req_lanes::OwnerRef<'a> {
            crate::sync::shared::req_lanes::OwnerRef::for_test(
                git,
                self.work.path(),
                "parentowner/parent-repo",
                "dev",
                tip,
            )
        }

        fn remote_control(&self, rel: &str) -> Option<Vec<u8>> {
            let git = GitBinary::new(std::path::PathBuf::from("git"));
            let out = git_sync::run_ok(
                &git,
                Path::new(&self.bare_path),
                &["show", &format!("dev:{rel}")],
            );
            out.ok().map(|o| o.stdout)
        }
    }

    fn writer_repo_fixture() -> Repository {
        Repository {
            id: 1,
            project_id: Some(1),
            github_name: Some("parentowner/parent-repo".into()),
            github_url: None,
            role: Some("server".into()),
            description: None,
            language: None,
            last_pushed_at: None,
            added_at: String::new(),
            updated_at: String::new(),
            local_path: None,
            github_id: Some(11),
            deploy_target: None,
        }
    }

    fn control_json(scope: &Scope) -> Vec<u8> {
        serde_json::to_vec(scope).unwrap()
    }

    fn parse_retirement(bytes: &[u8]) -> BTreeSet<Uuid> {
        // The final owner tip must carry the opaque record only: no binding,
        // no endpoint identity, no anchor identity anywhere in the bytes.
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            !text.contains("parentowner")
                && !text.contains("msowner")
                && !text.contains("parent-repo")
                && !text.contains("ms-repo")
                && !text.contains("binding"),
            "retirement evidence leaked topology: {text}"
        );
        let Control::Retirement(retired) = parse_control(bytes, "x").unwrap() else {
            panic!("final owner tip must carry the opaque retirement record: {text}");
        };
        retired
    }

    #[test]
    fn withdrawal_unpublished_scope_uses_only_generation_marker() {
        let git = GitBinary::new(std::path::PathBuf::from("git"));
        let mut spawn = |cmd: &mut std::process::Command| cmd.spawn().map_err(|e| e.to_string());
        let fixture = owner_fixture();
        let scope = fixture_scope();
        let withdrawn = scope.consent;
        let path = scope.control().unwrap();
        let marker = retirement_path(withdrawn, scope.sender);
        let repo = writer_repo_fixture();
        let pre_tip = fixture.tip();
        let mut owner = fixture.owner(&git, &pre_tip);
        deactivate(&scope, Some(withdrawn), &mut owner, &repo, &mut spawn).unwrap();
        assert_eq!(
            fixture.remote_control(&marker).as_deref(),
            Some(GENERATION_MARKER)
        );
        assert!(fixture.remote_control(&path).is_none());
        assert!(fixture
            .remote_control(&retirement_path(withdrawn, !scope.sender))
            .is_none());
        assert_eq!(
            owner_git(
                Path::new(&fixture.bare_path),
                &["ls-tree", "-r", "--name-only", "dev", "--", ".sdh"]
            ),
            marker,
        );
        assert!(read_scope(&repo, &marker, || panic!(
            "marker is outside lane discovery"
        ))
        .unwrap()
        .is_none());

        let mut stale = fixture.owner(&git, &pre_tip);
        let err = deactivate(&scope, Some(withdrawn), &mut stale, &repo, &mut spawn)
            .expect_err("a stale lease must not dispatch");
        assert!(err.contains("moved") || err.contains("retry"), "{err}");
        let withdrawn_tip = fixture.tip();
        let mut fresh = fixture.owner(&git, &withdrawn_tip);
        deactivate(&scope, Some(withdrawn), &mut fresh, &repo, &mut |_| {
            panic!("repeated withdrawal must not dispatch")
        })
        .unwrap();
        assert_eq!(fixture.tip(), withdrawn_tip);
        assert!(fixture.remote_control(&path).is_none());

        assert!(matches!(
            prepare_setup(&scope, &repo, &path, |path, cap| fresh.read_blob(path, cap)),
            Err(error) if error.contains("consent was retired")
        ));
        let mut new_scope = scope.clone();
        new_scope.consent = Uuid::new_v4();
        let (descriptor, needs_publication) =
            prepare_setup(&new_scope, &repo, &path, |path, cap| {
                fresh.read_blob(path, cap)
            })
            .unwrap();
        assert!(needs_publication);
        owner_git(fixture.work.path(), &["merge", "--ff-only", "origin/dev"]);
        fixture.seed_control(&path, &control_json(&descriptor));
        let mut next = fixture.owner(&git, &fixture.tip());
        deactivate(&scope, Some(withdrawn), &mut next, &repo, &mut |_| {
            panic!("the generation marker already makes withdrawal durable")
        })
        .unwrap();
        assert!(matches!(
            prepare_setup(&scope, &repo, &path, |path, cap| next.read_blob(path, cap)),
            Err(error) if error.contains("consent was retired")
        ));
        deactivate(&new_scope, Some(new_scope.consent), &mut next, &repo, &mut spawn).unwrap();
        assert_eq!(
            parse_retirement(&fixture.remote_control(&path).unwrap()),
            BTreeSet::from([new_scope.consent]),
        );
        assert!(matches!(
            prepare_setup(&scope, &repo, &path, |path, cap| next.read_blob(path, cap)),
            Err(error) if error.contains("consent was retired")
        ));
        assert_eq!(
            fixture.remote_control(&marker).as_deref(),
            Some(GENERATION_MARKER)
        );
    }

    #[test]
    fn withdrawal_integration_matching_and_older_inactive() {
        let git = GitBinary::new(std::path::PathBuf::from("git"));
        let mut spawn = |cmd: &mut std::process::Command| cmd.spawn().map_err(|e| e.to_string());
        let repo = writer_repo_fixture();

        // --- Case 2: a live descriptor of exactly the withdrawn generation
        // (matching). The deactivation replaces it with the opaque record —
        // the cleartext binding leaves the branch in the same write.
        let fixture2 = owner_fixture();
        let scope2 = fixture_scope();
        let withdrawn2 = scope2.consent;
        let path2 = scope2.control().unwrap();
        fixture2.seed_control(&path2, &control_json(&scope2));
        // The withdrawal must store the exact protocol bytes even when
        // this checkout would fail to clean a file under the control path.
        std::fs::write(
            fixture2.work.path().join(".git/info/attributes"),
            ".sdh/remote-req/*.json filter=fixture-missing\n",
        )
        .unwrap();
        owner_git(
            fixture2.work.path(),
            &["config", "filter.fixture-missing.required", "true"],
        );
        let mut owner2 = fixture2.owner(&git, &fixture2.tip());
        deactivate(&scope2, Some(withdrawn2), &mut owner2, &repo, &mut spawn).unwrap();
        let retired2 = parse_retirement(&fixture2.remote_control(&path2).expect("retirement replaces descriptor"));
        assert!(retired2.contains(&withdrawn2));

        // --- Case 3: a legacy inactive descriptor of an older generation A
        // withdrawing generation B. The final evidence retires both: the
        // inactive generation folds in, the withdrawal adds its own.
        let fixture3 = owner_fixture();
        let scope3 = fixture_scope();
        let withdrawn3 = scope3.consent;
        let mut legacy = scope3.clone();
        legacy.consent = Uuid::new_v4();
        legacy.active = false;
        let older = legacy.consent;
        let path3 = scope3.control().unwrap();
        fixture3.seed_control(&path3, &control_json(&legacy));
        let mut owner3 = fixture3.owner(&git, &fixture3.tip());
        deactivate(&scope3, Some(withdrawn3), &mut owner3, &repo, &mut spawn).unwrap();
        let retired3 = parse_retirement(&fixture3.remote_control(&path3).expect("merged retirement"));
        assert!(retired3.contains(&older), "{retired3:?}");
        assert!(retired3.contains(&withdrawn3), "{retired3:?}");

        // --- Legacy unattributed rows never certify through any of these
        // states: the cleanup must surface as unresolved.
        let fixture4 = owner_fixture();
        let scope4 = fixture_scope();
        let mut owner4 = fixture4.owner(&git, &fixture4.tip());
        let err = deactivate(&scope4, None, &mut owner4, &repo, &mut spawn)
            .expect_err("unattributed withdrawal must not complete");
        assert!(err.contains("unresolved"), "{err}");
        assert!(fixture4.remote_control(&scope4.control().unwrap()).is_none());
    }

    #[test]
    fn withdrawal_converts_matching_legacy_inactive_to_opaque_record() {
        let git = GitBinary::new(std::path::PathBuf::from("git"));
        let mut spawn = |cmd: &mut Command| cmd.spawn().map_err(|e| e.to_string());
        let fixture = owner_fixture();
        let repo = writer_repo_fixture();
        let mut legacy = fixture_scope();
        legacy.active = false;
        let path = legacy.control().unwrap();
        fixture.seed_control(&path, &control_json(&legacy));

        let mut owner = fixture.owner(&git, &fixture.tip());
        deactivate(&legacy, Some(legacy.consent), &mut owner, &repo, &mut spawn).unwrap();
        assert_eq!(
            parse_retirement(&fixture.remote_control(&path).unwrap()),
            BTreeSet::from([legacy.consent]),
        );
    }

    #[test]
    fn withdrawal_preserves_foreign_live_generation_and_leaves_room_to_retire_it() {
        let git = GitBinary::new(std::path::PathBuf::from("git"));
        let mut spawn = |cmd: &mut Command| cmd.spawn().map_err(|e| e.to_string());
        let fixture = owner_fixture();
        let repo = writer_repo_fixture();
        let mut live = fixture_scope();
        live.retired = (1..=(RETIREMENT_CAP - 2))
            .map(|id| Uuid::from_u128(id as u128))
            .collect();
        let path = live.control().unwrap();
        let bytes = serialize_descriptor(&live, &path).unwrap();
        assert!(bytes.len() > 8192);
        fixture.seed_control(&path, &bytes);
        let mut owner = fixture.owner(&git, &fixture.tip());

        let withdrawn = Uuid::new_v4();
        deactivate(&live, Some(withdrawn), &mut owner, &repo, &mut spawn).unwrap();
        live.retired.insert(withdrawn);
        let active_bytes = fixture.remote_control(&path).unwrap();
        let active = parse_control(&active_bytes, &path).unwrap();
        assert!(matches!(active, Control::Descriptor(scope) if scope == live));

        let extra = Uuid::new_v4();
        let err = deactivate(&live, Some(extra), &mut owner, &repo, &mut spawn).unwrap_err();
        assert!(err.contains("format cap"));
        assert_eq!(fixture.remote_control(&path).unwrap(), active_bytes);

        deactivate(&live, Some(live.consent), &mut owner, &repo, &mut spawn).unwrap();
        live.retired.insert(live.consent);
        assert_eq!(
            parse_retirement(&fixture.remote_control(&path).unwrap()),
            live.retired,
        );
        deactivate(&live, Some(withdrawn), &mut owner, &repo, &mut spawn).unwrap();
    }
}
