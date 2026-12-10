use super::{wire::Lane, *};
use crate::git_sync::{FileChange, FileContent, PushOutcome};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const PREFIX: &str = "docs/InOutBox/req-exchange";
const DIRECTORIES: [&str; 3] = ["docs", "InOutBox", "req-exchange"];
const MAX_TREE: u64 = 128 * 1024;
const MAX_COMMIT: u64 = 64 * 1024;
const MAX_ROUTES: usize = 512;
/// Blind retirement markers are permanent evidence, one per retired
/// never-published consent. They are bounded separately from the route
/// directories: adding the first marker at the route limit must not push
/// the ref past its own structural validation.
const MAX_BLIND: usize = 1024;
const MAX_LANE_BYTES: u64 = 4 * 1024 * 1024;
const BLIND_MARKER: &[u8] = b"retired\n";
const HISTORY_TIMEOUT: Duration = Duration::from_secs(20);
const AUTHOR: &str = "Solo Dev Hub";
const EMAIL: &str = "noreply@solodevhub.app";

/// Keep partially retrieved history across passes without promoting a cached
/// tip to authority. The durable checkpoint itself never leaves the DB.
#[derive(Default)]
pub(crate) struct Continuity(Mutex<BTreeMap<i64, TempDir>>);

impl Continuity {
    fn prove(&self, storage: &ExchangeStorage<'_>, side: Side, old: &str, tip: &str) -> Result<()> {
        let git = storage.git;
        let repo = storage.approval.binding.writer_repo(side);
        let id = storage.approval.binding.writer_id(side);
        let url = storage.url(side);
        let read_error = |detail| Error::Read {
            repo: repo.to_owned(),
            detail,
        };
        let mut caches = match storage.authz {
            Authz::Revocation => self.0.try_lock().map_err(|_| Error::HistoryPending)?,
            Authz::Consent { .. } => self.0.lock().unwrap(),
        };
        if !caches.contains_key(&id) {
            let cache = tempfile::tempdir()
                .map_err(|_| read_error("cannot open an isolated REQ history cache".into()))?;
            command(git, cache.path(), &["init", "--bare", "--template="]).map_err(read_error)?;
            caches.insert(id, cache);
        }
        let root = caches[&id].path();
        let contains = || git_sync::is_ancestor(git, root, old, tip).unwrap_or(false);
        if contains() {
            return Ok(());
        }
        let rewound = Error::Invalid(
            "remote REQ ref continuity failed: tip does not descend from the verified checkpoint",
        );
        // Optional history work is exactly what a ticket under pressure
        // must not start: the proof can always continue next pass from the
        // durable checkpoint, but a deep fetch started now would consume
        // the other withdrawal component's dispatch opportunity inside
        // this one.
        if storage.under_pressure() {
            return Err(Error::HistoryPending);
        }
        if !git_sync::is_shallow(git, root).map_err(read_error)? {
            if git_sync::rev_parse(git, root, tip)
                .map_err(read_error)?
                .is_some()
            {
                return Err(rewound);
            }
            // --deepen against an empty/full store can fetch full history.
            // Establish a shallow boundary for this freshly observed head.
            let observed = git_sync::fetch_structural_tip_until(
                git,
                root,
                &url,
                BRANCH,
                storage.history_deadline(),
            )
            .map_err(read_error)?;
            if observed != tip {
                return Err(Error::RefMoved);
            }
            if contains() {
                return Ok(());
            }
            if !git_sync::is_shallow(git, root).map_err(read_error)? {
                return Err(rewound);
            }
        }
        if storage.under_pressure() {
            return Err(Error::HistoryPending);
        }
        let observed = git_sync::deepen_structural_tip_until(
            git,
            root,
            &url,
            BRANCH,
            storage.history_deadline(),
        )
        .map_err(read_error)?;
        if observed != tip {
            return Err(Error::RefMoved);
        }
        if contains() {
            return Ok(());
        }
        if git_sync::is_shallow(git, root).map_err(read_error)? {
            return Err(Error::HistoryPending);
        }
        Err(rewound)
    }
}

/// What authorizes operations on this storage. Consent mode re-proves the
/// full delivery eligibility on every use. Revocation mode is limited to
/// withdrawing the approval's own consent: it never authorizes delivery and
/// does not require the peer endpoint, the audience map or the canonical
/// edge to still hold.
enum Authz<'a> {
    Consent {
        discovery: &'a Discovery,
        evidence: &'a EndpointEvidence,
    },
    Revocation,
}

/// One explicitly approved local writer; the other endpoint is read-only.
/// Takes no user-clone path, raw URL, arbitrary destination ref or file path.
/// Recreate per pass from current discovery, registration and audience facts.
pub struct ExchangeStorage<'a> {
    git: &'a GitBinary,
    writer: &'a LocalWriter,
    approval: &'a Approval,
    /// Opaque equality token attesting the exact visibility posture the
    /// local approval consented under — anchor and both endpoint
    /// visibilities together. Computed by the caller from the route's
    /// reviewed audience map; the storage only compares presence and
    /// equality. The wire handshake is valid only while both lanes attest
    /// this exact token.
    attestation: Revision,
    /// Absolute deadline for the scheduled revocation direction.
    deadline: Option<Instant>,
    authz: Authz<'a>,
    fetch_timeout: std::time::Duration,
    #[cfg(test)]
    fixture_urls: Option<[String; 2]>,
}

impl<'a> ExchangeStorage<'a> {
    pub fn new(
        git: &'a GitBinary,
        discovery: &'a Discovery,
        writer: &'a LocalWriter,
        evidence: &'a EndpointEvidence,
        approval: &'a Approval,
        attestation: Revision,
    ) -> Result<Self> {
        approval.check(discovery, writer, evidence)?;
        Ok(Self {
            git,
            writer,
            approval,
            attestation,
            deadline: None,
            authz: Authz::Consent { discovery, evidence },
            fetch_timeout: git_sync::NET_TIMEOUT,
            #[cfg(test)]
            fixture_urls: None,
        })
    }

    /// Narrowly scoped withdrawal/deactivation access: the same freshly
    /// verified writer removing exactly this approval's own consent. No
    /// discovery, peer evidence or audience re-evaluation is part of it.
    pub(crate) fn for_revocation(
        git: &'a GitBinary,
        writer: &'a LocalWriter,
        approval: &'a Approval,
        attestation: Revision,
        deadline: std::time::Instant,
    ) -> Result<Self> {
        approval.check_revocation(writer)?;
        Ok(Self {
            git,
            writer,
            approval,
            attestation,
            deadline: Some(deadline),
            authz: Authz::Revocation,
            // Withdrawal authority lives inside one fresh-evidence ticket:
            // the snapshot fetch is bounded well below the generic network
            // timeout so a degraded endpoint cannot consume the dispatch
            // opportunity it is supposed to enable. The deadline scheduler
            // in the revocation pass sizes its reserve against this bound.
            fetch_timeout: std::time::Duration::from_secs(20),
            #[cfg(test)]
            fixture_urls: None,
        })
    }

    /// Preserve the cap of each operation inside the direction's deadline.
    pub(crate) fn operation_deadline(&self, cap: Duration) -> Instant {
        let cap_deadline = Instant::now() + cap;
        self.deadline
            .map_or(cap_deadline, |deadline| deadline.min(cap_deadline))
    }

    fn history_deadline(&self) -> Instant {
        let cap = Instant::now() + HISTORY_TIMEOUT;
        self.deadline.map_or(cap, |deadline| {
            cap.min(
                deadline
                    .checked_sub(git_sync::REVOCATION_PUSH_TIMEOUT)
                    .unwrap_or(deadline),
            )
        })
    }

    pub(crate) fn under_pressure(&self) -> bool {
        self.history_deadline()
            .saturating_duration_since(Instant::now())
            < Duration::from_secs(10)
    }

    fn fetch_tip(
        &self,
        root: &Path,
        url: &str,
        cap: Duration,
    ) -> std::result::Result<String, String> {
        git_sync::fetch_structural_tip_until(
            self.git,
            root,
            url,
            BRANCH,
            self.operation_deadline(cap),
        )
    }

    #[cfg(test)]
    pub(crate) fn fixture_urls(mut self, sender: &Path, recipient: &Path) -> Self {
        self.fixture_urls = Some([sender, recipient].map(|p| {
            // Absolute but not necessarily existing: negative fixtures map an
            // endpoint to an unreachable repository on purpose.
            assert!(p.is_absolute());
            p.to_str().unwrap().to_owned()
        }));
        self
    }

    pub fn snapshot(&self) -> Result<Session<'_, 'a>> {
        self.check()?;
        // The existing Git adapter invokes Git in the given directory. Do
        // not run it with process-level overrides of that repo or its objects.
        for key in [
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
            "GIT_CONFIG",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
        ] {
            if std::env::var_os(key).is_some() {
                return Err(Error::Invalid(
                    "Git environment overrides the isolated REQ repository",
                ));
            }
        }
        let own = self.read(self.approval.side)?;
        let peer = match self.authz {
            // Withdrawal must not wait for the peer: consent is being
            // revoked precisely when the peer may be unreachable, and no
            // withdrawal operation reads the peer lane. Do not even contact
            // it — a peer that answers only by network timeout would
            // otherwise outlive the fresh-evidence window on every retry.
            // The unknown peer state is not absence; it advances nothing.
            Authz::Revocation => Snapshot {
                bare: tempfile::tempdir().map_err(|_| Error::Read {
                    repo: self.approval.binding.writer_repo(other(self.approval.side)).into(),
                    detail: "cannot open an isolated bare cache".into(),
                })?,
                tip: None,
                files: None,
                lane: None,
                blind_retired: false,
                degraded: true,
            },
            Authz::Consent { .. } => self.read(other(self.approval.side))?,
        };
        Ok(Session {
            storage: self,
            own,
            peer,
        })
    }

    fn check(&self) -> Result<()> {
        match self.authz {
            Authz::Consent { discovery, evidence } => {
                self.approval.check(discovery, self.writer, evidence)
            }
            Authz::Revocation => self.approval.check_revocation(self.writer),
        }
    }

    fn url(&self, side: Side) -> String {
        #[cfg(test)]
        if let Some(urls) = &self.fixture_urls {
            return urls[if side == Side::Sender { 0 } else { 1 }].clone();
        }
        git_sync::github_clone_url(self.approval.binding.writer_repo(side))
    }

    fn read(&self, side: Side) -> Result<Snapshot> {
        let repo = self.approval.binding.writer_repo(side);
        let read_error = |detail| Error::Read {
            repo: repo.to_owned(),
            detail,
        };
        let bare = tempfile::tempdir()
            .map_err(|_| read_error("cannot open an isolated bare cache".into()))?;
        let root = bare.path();
        command(self.git, root, &["init", "--bare", "--template="]).map_err(read_error)?;
        let tip = match self.fetch_tip(root, &self.url(side), self.fetch_timeout) {
            Ok(tip) => Some(tip),
            // The exposed structural adapter renders NetError as
            // "<kind>: <operation>: <stderr>". Never treat GitHub's
            // intentionally ambiguous repository-not-found/auth as absence.
            Err(e)
                if e == format!(
                    "Other: git fetch structural ref failed: fatal: couldn't find remote ref {REF}"
                ) =>
            {
                None
            }
            Err(e) => return Err(read_error(e)),
        };
        let key = self.approval.binding.key()?;
        let files = if let Some(tip) = &tip {
            read_files(self.git, root, tip, &key).map_err(read_error)?
        } else {
            None
        };
        let lane = files
            .as_ref()
            .map(|files| Lane::decode(&self.approval.binding, side, &key, files.clone()))
            .transpose()?;
        let blind_retired = match &tip {
            Some(tip) => blind_retired(self.git, root, tip, self.approval.consent)
                .map_err(read_error)?,
            None => false,
        };
        Ok(Snapshot {
            bare,
            tip,
            files,
            lane,
            blind_retired,
            degraded: false,
        })
    }

    fn push(
        &self,
        cache: &Path,
        next: &str,
        expected: Option<&str>,
        peer_expected: Option<Option<&str>>,
        at_spawn: &mut git_sync::PushSpawn<'_>,
    ) -> Result<()> {
        self.check()?;
        let write_error = |detail| Error::Write {
            repo: self.writer.repo.clone(),
            detail,
        };
        let url = self.url(self.approval.side);
        let remote = format!("sdh-req-{}", uuid::Uuid::new_v4().simple());
        let hooks = cache.join("sdh-empty-hooks");
        std::fs::create_dir_all(&hooks)
            .map_err(|_| write_error("cannot isolate Git hooks".into()))?;
        let hooks = hooks
            .to_str()
            .ok_or_else(|| write_error("invalid Git hooks directory".into()))?;
        let keys = [
            (format!("remote.{remote}.url"), url.as_str()),
            (format!("remote.{remote}.pushurl"), url.as_str()),
            (format!("remote.{remote}.mirror"), "false"),
            (format!("http.{url}.followRedirects"), "false"),
            ("http.followRedirects".into(), "false"),
            ("protocol.allow".into(), "never"),
            ("protocol.https.allow".into(), "always"),
            ("push.followTags".into(), "false"),
            ("push.recurseSubmodules".into(), "no"),
            ("core.hooksPath".into(), hooks),
        ];
        for (key, value) in keys {
            git_sync::config_set(self.git, cache, &key, value).map_err(write_error)?;
        }
        #[cfg(test)]
        if self.fixture_urls.is_some() {
            git_sync::config_set(self.git, cache, "protocol.file.allow", "always")
                .map_err(write_error)?;
        }
        let resolved = command(
            self.git,
            cache,
            &["remote", "get-url", "--push", "--all", &remote],
        )
        .map_err(write_error)?;
        if resolved != url {
            return Err(write_error(
                "Git rewrote the exact bound REQ push URL".into(),
            ));
        }
        let mut peer_error = None;
        let mut recheck_then_spawn = |cmd: &mut std::process::Command| {
            if let Some(expected) = peer_expected {
                let peer = self.read(other(self.approval.side)).and_then(|seen| {
                    if seen.tip.as_deref() == expected {
                        Ok(())
                    } else {
                        Err(Error::RefMoved)
                    }
                });
                if let Err(e) = peer {
                    peer_error = Some(e);
                    return Err("peer ref not revalidated".into());
                }
            }
            at_spawn(cmd)
        };
        let deadline = self
            .deadline
            .map(|d| d.min(Instant::now() + git_sync::REVOCATION_PUSH_TIMEOUT));
        let outcome = git_sync::push_refs_checked_at_spawn_until(
            self.git,
            cache,
            &remote,
            &[(next, BRANCH, expected)],
            &mut recheck_then_spawn,
            deadline,
        );
        if let Some(e) = peer_error {
            return Err(e);
        }
        let outcome = outcome.map_err(|(dispatched, error)| {
            write_error(if dispatched {
                format!("push dispatched; result unconfirmed, refetch before retry: {error}")
            } else {
                format!("push not dispatched: {error}")
            })
        })?;
        match outcome.as_slice() {
            [(branch, PushOutcome::Pushed | PushOutcome::UpToDate)] if branch == BRANCH => Ok(()),
            [(_, PushOutcome::RejectedNonFastForward)] => Err(Error::RefMoved),
            [(_, PushOutcome::RejectedProtected(detail) | PushOutcome::RejectedOther(detail))] => {
                Err(write_error(detail.clone()))
            }
            _ => Err(write_error(
                "push dispatched without a checked acknowledgement; refetch before retry".into(),
            )),
        }
    }
}

struct Snapshot {
    bare: TempDir,
    tip: Option<String>,
    files: Option<BTreeMap<String, Vec<u8>>>,
    lane: Option<Lane>,
    /// A blind retirement marker for exactly this approval's consent exists
    /// at the tip. The blind namespace carries no binding, anchor or
    /// endpoint metadata: retiring consent that never reached the wire must
    /// not be the act that first discloses the topology to a wider audience.
    blind_retired: bool,
    /// The peer could not be read at all during revocation. This is unknown,
    /// not absence: no checkpoint or delivery decision may treat it as empty.
    degraded: bool,
}

/// One-use publication plan, based on exact fetched Git tips. A ref race or
/// ambiguous push outcome is not delivery; retry from a fresh snapshot.
pub struct Session<'s, 'a> {
    storage: &'s ExchangeStorage<'a>,
    own: Snapshot,
    peer: Snapshot,
}

impl Session<'_, '_> {
    pub(crate) fn has_own_lane(&self) -> bool {
        self.own.lane.is_some()
    }

    /// This writer's own lane retires exactly this approval's consent. An
    /// active route meeting the retirement of its own grant must disarm
    /// locally; a consent freshly renewed through the explicit approval
    /// ceremony is simply not retired and re-offers without any crossing
    /// permission.
    pub(crate) fn own_consent_retired(&self) -> bool {
        self.own.blind_retired
            || self
                .own
                .lane
                .as_ref()
                .is_some_and(|lane| lane.retires(self.storage.approval.consent))
    }

    pub(in crate::sync::topology) fn has_peer_offer(&self) -> bool {
        self.storage.approval.side == Side::Recipient
            && self.peer.lane.as_ref().is_some_and(Lane::active_offer)
    }

    pub fn requests(&self) -> Vec<ReqName> {
        self.own
            .lane
            .iter()
            .chain(self.peer.lane.iter())
            .flat_map(Lane::names)
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Inspect this pinned snapshot. Before changing local lane files, use
    /// `settle` with the last persisted checkpoint instead.
    pub fn progress(&self, name: &ReqName) -> Result<Progress> {
        self.storage.check()?;
        // Both directions filter the own lane by this approval's exact
        // consent: another installation of the same writer holds a different
        // grant, and its standing offer or acknowledgement is never this
        // installation's handshake — not for delivery progress, not for
        // checkpoint settlement, not for local reconciliation.
        let (sender, recipient) = match self.storage.approval.side {
            Side::Sender => (
                self.own
                    .lane
                    .as_ref()
                    .filter(|lane| lane.approved_sender(self.storage.approval)),
                self.peer.lane.as_ref(),
            ),
            Side::Recipient => (
                self.peer.lane.as_ref(),
                self.own
                    .lane
                    .as_ref()
                    .filter(|lane| lane.approved_recipient(self.storage.approval)),
            ),
        };
        Ok(wire::progress(
            sender,
            recipient,
            &self.storage.attestation,
            name,
        ))
    }

    /// Settle an observation at the generation captured when the pass began.
    /// Persist the updated checkpoint before applying the returned progress.
    pub fn settle(
        &self,
        checkpoint: &mut Checkpoint,
        expected_generation: u64,
    ) -> Result<Progress> {
        let progress = self.progress(&checkpoint.name)?;
        checkpoint.settle(
            expected_generation,
            &self.storage.approval.binding,
            progress,
        )
    }

    pub(in crate::sync::topology) fn ensure_remote_tips(&self) -> Result<()> {
        self.storage.check()?;
        let local = self.storage.approval.side;
        for (side, expected) in [(local, &self.own.tip), (other(local), &self.peer.tip)] {
            if &self.storage.read(side)?.tip != expected {
                return Err(Error::RefMoved);
            }
        }
        Ok(())
    }

    /// If the immediate parent cannot prove progression, retrieve one more
    /// bounded history batch. Only fresh refs can advance the checkpoint.
    /// Revocation never waits on this bookkeeping: an unreadable, missing or
    /// unproven side keeps its prior checkpoint instead of blocking consent
    /// withdrawal, and a later pass faces the same gap under full proof.
    pub(in crate::sync::topology) fn checkpoint_refs(
        &self,
        continuity: &Continuity,
        prior: &[Option<String>; 2],
    ) -> Result<[Option<String>; 2]> {
        let lenient = matches!(self.storage.authz, Authz::Revocation);
        let local = self.storage.approval.side;
        let mut result = [self.own.tip.clone(), self.peer.tip.clone()];
        for (i, (side, snapshot)) in [(local, &self.own), (other(local), &self.peer)]
            .into_iter()
            .enumerate()
        {
            if snapshot.degraded {
                result[i] = prior[i].clone();
                continue;
            }
            let Some(old) = &prior[i] else { continue };
            let Some(tip) = snapshot.tip.as_ref() else {
                if lenient {
                    result[i] = prior[i].clone();
                    continue;
                }
                return Err(Error::RefMoved);
            };
            if old == tip {
                continue;
            }
            let git = self.storage.git;
            let cache = snapshot.bare.path();
            let commit =
                command(git, cache, &["cat-file", "commit", tip]).map_err(|_| Error::RefMoved)?;
            if commit
                .lines()
                .take_while(|line| !line.is_empty())
                .any(|line| line.strip_prefix("parent ") == Some(old.as_str()))
            {
                continue;
            }
            if lenient {
                if continuity.prove(self.storage, side, old, tip).is_err() {
                    result[i] = prior[i].clone();
                }
                continue;
            }
            continuity.prove(self.storage, side, old, tip)?;
        }
        Ok(result)
    }

    /// Caller supplies a verified local sender action for this exact lane
    /// (e.g. claimed sender outbox marker or explicit confirmation event).
    pub fn close_intent(&self, request: &RequestRevision, via: CloseVia) -> Result<CloseIntent> {
        if self.storage.approval.side != Side::Sender
            || !self
                .progress(&request.name)?
                .open
                .is_some_and(|open| open.request == *request)
        {
            return Err(Error::Invalid(
                "REQ close intent must come from the active sender lane",
            ));
        }
        Ok(CloseIntent {
            request: request.clone(),
            via,
        })
    }

    /// Retirement of exactly this approval's consent in the blind
    /// namespace. A missing lane stays private. A full lane owned by a
    /// different grant can keep its own manifest and Markdown unchanged.
    pub(in crate::sync::topology) fn publish_blind_retirement(
        self,
        at_spawn: &mut git_sync::PushSpawn<'_>,
    ) -> Result<Outcome> {
        self.storage.check()?;
        if !matches!(self.storage.authz, Authz::Revocation) {
            return Err(Error::Invalid(
                "REQ blind retirement is withdrawal authority only",
            ));
        }
        let consent = self.storage.approval.consent;
        if self.own.lane.as_ref().and_then(Lane::active_consent) == Some(consent) {
            return Err(Error::Invalid(
                "REQ blind retirement cannot scrub an active grant",
            ));
        }
        if self.own_consent_retired() {
            return Ok(Outcome::AlreadyCurrent);
        }
        let git = self.storage.git;
        let bare = self.own.bare.path();
        let writer = self.storage.writer.repo.clone();
        let write_error = |detail| Error::Write {
            repo: writer.clone(),
            detail,
        };
        let sha = write_blob(git, bare, BLIND_MARKER).map_err(write_error)?;
        let change = FileChange {
            rel_path: PathBuf::from(blind_path(self.storage.approval.consent)),
            content: Some(FileContent::Blob {
                sha,
                mode: "100644".into(),
            }),
        };
        let tip = match self.own.tip {
            Some(tip) => tip,
            None => {
                let tree = command(git, bare, &["write-tree"]).map_err(write_error)?;
                let root = command(
                    git,
                    bare,
                    &[
                        "-c",
                        "user.name=Solo Dev Hub",
                        "-c",
                        "user.email=noreply@solodevhub.app",
                        "-c",
                        "commit.gpgsign=false",
                        "commit-tree",
                        &tree,
                        "-m",
                        "initialize SDH REQ exchange",
                    ],
                )
                .map_err(write_error)?;
                self.storage.push(bare, &root, None, None, at_spawn)?;
                root
            }
        };
        let next = commit_lane(git, bare, &tip, &[change]).map_err(write_error)?;
        // Never push content the detached read-back cannot confirm: the
        // blind path must be exactly the marker just written, and the
        // candidate must pass the same structural validation a reader
        // would apply — including the namespace bound at the route limit.
        validate_candidate_blind(git, bare, &next).map_err(write_error)?;
        if !blind_retired(git, bare, &next, self.storage.approval.consent).map_err(write_error)? {
            return Err(write_error(
                "detached REQ blind retirement changed before push".into(),
            ));
        }
        self.storage.push(bare, &next, Some(&tip), None, at_spawn)?;
        Ok(Outcome::Published)
    }

    #[cfg(test)]
    pub fn publish(self, action: Action<'_>) -> Result<Outcome> {
        self.publish_at_spawn(action, &mut |cmd| cmd.spawn().map_err(|e| e.to_string()))
    }

    pub(in crate::sync::topology) fn publish_at_spawn(
        self,
        action: Action<'_>,
        at_spawn: &mut git_sync::PushSpawn<'_>,
    ) -> Result<Outcome> {
        self.storage.check()?;
        let withdrawal = matches!(action, Action::WithdrawOffer | Action::RevokeAcknowledgement);
        if self.own.blind_retired && !withdrawal {
            return Err(Error::Invalid("REQ consent was already withdrawn"));
        }
        // The revocation authority is withdrawal-only at the storage
        // boundary, not just at its current caller: no delivery action and
        // no consent re-arming ever passes it, however the lane looks.
        if matches!(self.storage.authz, Authz::Revocation) && !withdrawal {
            return Err(Error::Invalid(
                "REQ revocation session only withdraws this approval's consent",
            ));
        }
        let recheck_peer = !matches!(
            action,
            Action::Offer | Action::WithdrawOffer | Action::RevokeAcknowledgement
        );
        // An own-ref CAS cannot protect the peer. Re-read it after local
        // push preparation, just before the caller's authority/spawn fence.
        let peer_expected = recheck_peer.then_some(self.peer.tip.as_deref());
        let own = self.own.lane.as_ref();
        let lane = wire::apply(
            self.storage.approval,
            &self.storage.attestation,
            own,
            self.peer.lane.as_ref(),
            action,
        )?;
        let different_grant = own.and_then(Lane::active_consent) != Some(self.storage.approval.consent);
        if Some(&lane) == own || (self.own.blind_retired && different_grant) {
            return Ok(Outcome::AlreadyCurrent);
        }
        let files = match lane.encode() {
            Err(error) if error == wire::LANE_BYTE_BUDGET
                && matches!(self.storage.authz, Authz::Revocation)
                && different_grant =>
            {
                return self.publish_blind_retirement(at_spawn);
            }
            encoded => encoded?,
        };
        let previous = self.own.files.unwrap_or_default();
        let git = self.storage.git;
        let bare = self.own.bare.path();
        let writer = self.storage.writer.repo.clone();
        let write_error = |detail| Error::Write {
            repo: writer.clone(),
            detail,
        };
        let prefix = format!("{PREFIX}/{}", self.storage.approval.binding.key()?);
        let mut changes = Vec::new();
        for name in previous.keys().filter(|name| !files.contains_key(*name)) {
            changes.push(FileChange {
                rel_path: PathBuf::from(format!("{prefix}/{name}")),
                content: None,
            });
        }
        for (name, bytes) in files {
            if previous.get(&name) != Some(&bytes) {
                let sha = write_blob(git, bare, &bytes).map_err(write_error)?;
                changes.push(FileChange {
                    rel_path: PathBuf::from(format!("{prefix}/{name}")),
                    content: Some(FileContent::Blob {
                        sha,
                        mode: "100644".into(),
                    }),
                });
            }
        }
        let tip = match self.own.tip {
            Some(tip) => tip,
            None => {
                let tree = command(git, bare, &["write-tree"]).map_err(write_error)?;
                let root = command(
                    git,
                    bare,
                    &[
                        "-c",
                        "user.name=Solo Dev Hub",
                        "-c",
                        "user.email=noreply@solodevhub.app",
                        "-c",
                        "commit.gpgsign=false",
                        "commit-tree",
                        &tree,
                        "-m",
                        "initialize SDH REQ exchange",
                    ],
                )
                .map_err(write_error)?;
                self.storage
                    .push(bare, &root, None, peer_expected, at_spawn)?;
                root
            }
        };
        let next = commit_lane(git, bare, &tip, &changes).map_err(write_error)?;
        // Catch transformations via local Git configuration before any push.
        let written = read_files(git, bare, &next, &self.storage.approval.binding.key()?)
            .map_err(write_error)?
            .ok_or_else(|| write_error("detached REQ lane is missing".into()))?;
        if Lane::decode(
            &self.storage.approval.binding,
            self.storage.approval.side,
            &self.storage.approval.binding.key()?,
            written,
        )? != lane
        {
            return Err(write_error(
                "detached REQ contents changed before push".into(),
            ));
        }
        self.storage
            .push(bare, &next, Some(&tip), peer_expected, at_spawn)?;
        Ok(Outcome::Published)
    }
}

fn commit_lane(
    git: &GitBinary,
    bare: &Path,
    tip: &str,
    changes: &[FileChange],
) -> std::result::Result<String, String> {
    // The existing detached-index helper uses update-index --force-remove
    // for deletes; Git demands a work-tree context for that command even
    // when the files exist only in its temporary index. Point it at an empty
    // disposable directory, never check out files, and restore bare mode
    // before inspecting or publishing the commit.
    let empty = if changes.iter().any(|change| change.content.is_none()) {
        let empty =
            tempfile::tempdir().map_err(|_| "cannot isolate the REQ deletion index context")?;
        let path = empty
            .path()
            .to_str()
            .ok_or("invalid Git deletion context path")?;
        git_sync::config_set(git, bare, "core.bare", "false")?;
        git_sync::config_set(git, bare, "core.worktree", path)?;
        Some(empty)
    } else {
        None
    };
    let committed = git_sync::commit_files_onto_rev(
        git,
        bare,
        tip,
        changes,
        "update SDH REQ exchange",
        AUTHOR,
        EMAIL,
    );
    if empty.is_some() {
        command(
            git,
            bare,
            &["config", "--local", "--unset", "core.worktree"],
        )?;
        git_sync::config_set(git, bare, "core.bare", "true")?;
    }
    committed?.ok_or_else(|| "REQ change did not create a detached commit".into())
}

fn write_blob(git: &GitBinary, bare: &Path, bytes: &[u8]) -> std::result::Result<String, String> {
    // Never pass REQ payloads through a global attributes/smudge/clean filter.
    let mut file =
        tempfile::NamedTempFile::new_in(bare).map_err(|_| "cannot spool a bounded REQ blob")?;
    file.write_all(bytes)
        .and_then(|_| file.flush())
        .map_err(|_| "cannot spool a bounded REQ blob")?;
    let path = file
        .path()
        .to_str()
        .ok_or("invalid temporary Git blob path")?;
    command(
        git,
        bare,
        &["hash-object", "-w", "--no-filters", "--", path],
    )
}

fn other(side: Side) -> Side {
    match side {
        Side::Sender => Side::Recipient,
        Side::Recipient => Side::Sender,
    }
}

fn command(git: &GitBinary, bare: &Path, args: &[&str]) -> std::result::Result<String, String> {
    let output = git_sync::run_ok(git, bare, args)?;
    String::from_utf8(output.stdout)
        .map(|s| s.trim().to_owned())
        .map_err(|_| "invalid Git output".into())
}

fn object_size(
    git: &GitBinary,
    bare: &Path,
    oid: &str,
    max: u64,
) -> std::result::Result<u64, String> {
    let size: u64 = command(git, bare, &["cat-file", "-s", oid])?
        .parse()
        .map_err(|_| "invalid REQ object size")?;
    if size > max {
        return Err("REQ Git object exceeds its byte budget".into());
    }
    Ok(size)
}

#[derive(PartialEq, Eq)]
enum Mode {
    Tree,
    Blob,
}

struct Entry {
    mode: Mode,
    oid: String,
    name: String,
}

/// Check the tree object's byte size before running ls-tree; no recursive,
/// unbounded tree listings, no symlinks/executables/gitlinks read as Markdown.
fn list(git: &GitBinary, bare: &Path, oid: &str) -> std::result::Result<Vec<Entry>, String> {
    object_size(git, bare, oid, MAX_TREE)?;
    let out = git_sync::run_ok(git, bare, &["ls-tree", "-z", oid])?;
    let out = std::str::from_utf8(&out.stdout).map_err(|_| "REQ Git path is not UTF-8")?;
    out.split_terminator('\0')
        .map(|entry| {
            let (head, name) = entry.split_once('\t').ok_or("invalid REQ tree entry")?;
            let (mode, oid) = if let Some(oid) = head.strip_prefix("040000 tree ") {
                (Mode::Tree, oid)
            } else if let Some(oid) = head.strip_prefix("100644 blob ") {
                (Mode::Blob, oid)
            } else {
                return Err("unexpected object mode in REQ exchange ref".into());
            };
            Ok(Entry {
                mode,
                oid: oid.into(),
                name: name.into(),
            })
        })
        .collect()
}

fn read_files(
    git: &GitBinary,
    bare: &Path,
    tip: &str,
    key: &str,
) -> std::result::Result<Option<BTreeMap<String, Vec<u8>>>, String> {
    object_size(git, bare, tip, MAX_COMMIT)?;
    if command(git, bare, &["cat-file", "-t", tip])? != "commit" {
        return Err("REQ writer ref is not a commit".into());
    }
    let mut oid = command(
        git,
        bare,
        &["rev-parse", "--verify", &format!("{tip}^{{tree}}")],
    )?;
    for (level, name) in DIRECTORIES.into_iter().enumerate() {
        let entries = list(git, bare, &oid)?;
        match entries.as_slice() {
            [] if level == 0 => return Ok(None),
            [entry] if entry.mode == Mode::Tree && entry.name == name => oid = entry.oid.clone(),
            _ => return Err("REQ exchange ref contains foreign paths".into()),
        }
    }
    let routes = list(git, bare, &oid)?;
    let route_count = routes.iter().filter(|entry| entry.name != "blind").count();
    let blind_count = routes.iter().filter(|entry| entry.name == "blind").count();
    if route_count > MAX_ROUTES
        || blind_count > 1
        || routes.iter().any(|entry| {
            entry.mode != Mode::Tree
                || (entry.name != "blind" && Revision::try_from(entry.name.clone()).is_err())
        })
    {
        return Err("invalid or excessive REQ route directories".into());
    }
    // The blind namespace is validated as a whole, under its own bound:
    // every entry must be a regular file whose name is exactly one consent
    // identifier. Foreign shapes here are as fatal as foreign routes.
    if blind_count == 1 {
        let blind = routes.iter().find(|entry| entry.name == "blind").unwrap();
        validate_blind_tree(git, bare, &blind.oid)?;
    }
    let Some(route) = routes.iter().find(|entry| entry.name == key) else {
        return Ok(None);
    };
    let entries = list(git, bare, &route.oid)?;
    if entries.len() > wire::MAX_FILES || entries.iter().any(|entry| entry.mode != Mode::Blob) {
        return Err("invalid or excessive REQ route files".into());
    }
    let mut files = BTreeMap::new();
    let mut size = 0;
    for entry in entries {
        let max = if entry.name == wire::MANIFEST {
            // The decoder checks the tighter active limit after it has
            // verified the manifest, its grant and its bound Markdown.
            wire::MAX_WITHDRAWN_MANIFEST
        } else {
            let name = entry
                .name
                .strip_suffix(".response.md")
                .map_or_else(|| entry.name.clone(), |stem| format!("{stem}.md"));
            ReqName::new(&name).map_err(|e| e.to_string())?;
            wire::MAX_MARKDOWN
        };
        let bytes = git_sync::blob_capped(git, bare, &entry.oid, max.min(MAX_LANE_BYTES - size))?;
        size += bytes.len() as u64;
        if files.insert(entry.name, bytes).is_some() {
            return Err("duplicate REQ route path".into());
        }
    }
    Ok(Some(files))
}

/// Blind retirement markers live one level below the route directories:
/// `docs/InOutBox/req-exchange/blind/<consent-uuid>`. The path is the whole
/// evidence — a random consent identifier commits to no anchor, endpoint or
/// repository identity, so its publication discloses nothing to a wider
/// audience. A still-active copy of the same approval knows its own consent
/// and must check exactly this path before creating its lane.
fn blind_path(consent: uuid::Uuid) -> String {
    format!("{PREFIX}/blind/{}", consent.simple())
}

/// Structural validation of the whole blind namespace: bounded count,
/// every entry a regular file named by exactly one consent identifier.
/// Applied identically to refs being read and to candidate commits about
/// to be pushed, so a write can never publish a tree the next reader
/// would reject.
/// Validate the blind namespace of a candidate commit exactly as a reader
/// would: navigate the fixed prefix, then apply the whole-tree structural
/// checks. A write must never publish a tree the next reader rejects.
fn validate_candidate_blind(
    git: &GitBinary,
    bare: &Path,
    commit: &str,
) -> std::result::Result<(), String> {
    let mut oid = command(
        git,
        bare,
        &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
    )?;
    for name in DIRECTORIES {
        let entries = list(git, bare, &oid)?;
        match entries.as_slice() {
            [entry] if entry.mode == Mode::Tree && entry.name == name => oid = entry.oid.clone(),
            _ => return Err("REQ candidate contains foreign paths".into()),
        }
    }
    let routes = list(git, bare, &oid)?;
    let route_count = routes.iter().filter(|entry| entry.name != "blind").count();
    if route_count > MAX_ROUTES
        || routes.iter().filter(|entry| entry.name == "blind").count() > 1
        || routes.iter().any(|entry| {
            entry.mode != Mode::Tree
                || (entry.name != "blind" && Revision::try_from(entry.name.clone()).is_err())
        })
    {
        return Err("invalid or excessive REQ candidate route directories".into());
    }
    if let Some(blind) = routes.iter().find(|entry| entry.name == "blind") {
        validate_blind_tree(git, bare, &blind.oid)?;
    }
    Ok(())
}

fn validate_blind_tree(
    git: &GitBinary,
    bare: &Path,
    blind_oid: &str,
) -> std::result::Result<(), String> {
    let entries = list(git, bare, blind_oid)?;
    if entries.len() > MAX_BLIND {
        return Err("excessive REQ blind retirements".into());
    }
    // Names and modes alone do not establish the advertised invariant that
    // every marker is exactly the fixed eight bytes: a noncanonical blob
    // under a well-formed consent-shaped name would otherwise be preserved
    // by every later writer. The canonical blob id is computed locally in
    // this repository's own object format — one hash-object call, no blob
    // download — and every entry must be exactly that object.
    let canonical = git_sync::hash_object_compute_raw(git, bare, BLIND_MARKER)
        .map_err(|_| "cannot derive the canonical REQ blind marker".to_string())?;
    for entry in entries {
        let hex32 = entry.name.len() == 32
            && entry.name.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        if entry.mode != Mode::Blob || !hex32 || entry.oid != canonical {
            return Err("invalid REQ blind retirement entry".into());
        }
    }
    Ok(())
}

fn blind_retired(
    git: &GitBinary,
    bare: &Path,
    tip: &str,
    consent: uuid::Uuid,
) -> std::result::Result<bool, String> {
    object_size(git, bare, tip, MAX_COMMIT)?;
    let out = command(
        git,
        bare,
        &["ls-tree", tip, "--", &blind_path(consent)],
    )?;
    if out.is_empty() {
        return Ok(false);
    }
    let mut words = out.split_whitespace();
    let (Some("100644"), Some("blob"), Some(oid)) =
        (words.next(), words.next(), words.next())
    else {
        return Err("REQ blind retirement is not a regular file".into());
    };
    let bytes = git_sync::blob_capped(git, bare, oid, 4096)?;
    // The marker is not a free-form note: excess or misleading content has
    // no place in a namespace whose purpose is zero disclosure.
    if bytes != BLIND_MARKER {
        return Err("invalid REQ blind retirement content".into());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revocation_defers_when_the_history_cache_is_busy() {
        let fixture = super::super::tests::Fixture::new(Audience::Private);
        let storage = fixture.revocation_storage(Instant::now() + Duration::from_secs(90));
        let continuity = Continuity::default();
        let _busy = continuity.0.lock().unwrap();
        let result = continuity.prove(&storage, Side::Sender, &"0".repeat(40), &"1".repeat(40));
        assert_eq!(result, Err(Error::HistoryPending));
    }

    #[test]
    fn canonical_blind_oid_ignores_path_filters() {
        let git = GitBinary(PathBuf::from("git"));
        let temp = tempfile::tempdir().unwrap();
        let bare = temp.path();
        command(&git, bare, &["init", "--bare", "--template="]).unwrap();
        let attrs = bare.join("blind.attributes");
        std::fs::write(&attrs, b"* working-tree-encoding=UTF-16\n").unwrap();
        command(
            &git,
            bare,
            &["config", "core.attributesFile", attrs.to_str().unwrap()],
        )
        .unwrap();
        let path = blind_path(uuid::Uuid::new_v4());
        assert!(git_sync::hash_object_write(&git, bare, path, BLIND_MARKER).is_err());
        let oid = write_blob(&git, bare, BLIND_MARKER).unwrap();
        assert_eq!(
            git_sync::hash_object_compute_raw(&git, bare, BLIND_MARKER).unwrap(),
            oid
        );
        assert_eq!(
            git_sync::blob_capped(&git, bare, &oid, 64).unwrap(),
            BLIND_MARKER
        );
    }
}
