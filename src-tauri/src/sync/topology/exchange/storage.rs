use super::{wire::Lane, *};
use crate::git_sync::{FileChange, FileContent, PushOutcome};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::PathBuf,
};
use tempfile::TempDir;

const PREFIX: &str = "docs/InOutBox/req-exchange";
const DIRECTORIES: [&str; 3] = ["docs", "InOutBox", "req-exchange"];
const MAX_TREE: u64 = 128 * 1024;
const MAX_COMMIT: u64 = 64 * 1024;
const MAX_ROUTES: usize = 512;
const MAX_LANE_BYTES: u64 = 4 * 1024 * 1024;
const AUTHOR: &str = "Solo Dev Hub";
const EMAIL: &str = "noreply@solodevhub.app";

/// One explicitly approved local writer; the other endpoint is read-only.
/// Takes no user-clone path, raw URL, arbitrary destination ref or file path.
/// Recreate per pass from current discovery, registration and audience facts.
pub struct ExchangeStorage<'a> {
    git: &'a GitBinary,
    discovery: &'a Discovery,
    writer: &'a LocalWriter,
    evidence: &'a EndpointEvidence,
    approval: &'a Approval,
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
    ) -> Result<Self> {
        approval.check(discovery, writer, evidence)?;
        Ok(Self {
            git,
            discovery,
            writer,
            evidence,
            approval,
            #[cfg(test)]
            fixture_urls: None,
        })
    }

    #[cfg(test)]
    pub(super) fn fixture_urls(mut self, sender: &Path, recipient: &Path) -> Self {
        self.fixture_urls = Some([sender, recipient].map(|p| {
            assert!(p.is_absolute() && p.is_dir());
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
        let peer = self.read(other(self.approval.side))?;
        Ok(Session {
            storage: self,
            own,
            peer,
        })
    }

    fn check(&self) -> Result<()> {
        self.approval
            .check(self.discovery, self.writer, self.evidence)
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
        let tip = match git_sync::fetch_structural_tip(self.git, root, &self.url(side), BRANCH) {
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
        Ok(Snapshot {
            bare,
            tip,
            files,
            lane,
        })
    }

    fn push(&self, cache: &Path, next: &str, expected: Option<&str>) -> Result<()> {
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
        let outcome =
            git_sync::push_refs_checked(self.git, cache, &remote, &[(next, BRANCH, expected)])
                .map_err(|e| write_error(e.to_string()))?;
        match outcome.as_slice() {
            [(branch, PushOutcome::Pushed | PushOutcome::UpToDate)] if branch == BRANCH => Ok(()),
            [(_, PushOutcome::RejectedNonFastForward)] => Err(Error::RefMoved),
            [(_, PushOutcome::RejectedProtected(detail) | PushOutcome::RejectedOther(detail))] => {
                Err(write_error(detail.clone()))
            }
            _ => Err(write_error(
                "no checked push acknowledgement for REQ writer ref".into(),
            )),
        }
    }
}

struct Snapshot {
    bare: TempDir,
    tip: Option<String>,
    files: Option<BTreeMap<String, Vec<u8>>>,
    lane: Option<Lane>,
}

/// One-use publication plan, based on exact fetched Git tips. A ref race or
/// ambiguous push outcome is not delivery; retry from a fresh snapshot.
pub struct Session<'s, 'a> {
    storage: &'s ExchangeStorage<'a>,
    own: Snapshot,
    peer: Snapshot,
}

impl Session<'_, '_> {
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
        let (sender, recipient) = match self.storage.approval.side {
            Side::Sender => (self.own.lane.as_ref(), self.peer.lane.as_ref()),
            Side::Recipient => (
                self.peer.lane.as_ref(),
                self.own
                    .lane
                    .as_ref()
                    .filter(|lane| lane.approved_recipient(self.storage.approval)),
            ),
        };
        Ok(wire::progress(sender, recipient, name))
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

    pub fn publish(self, action: Action<'_>) -> Result<Outcome> {
        self.storage.check()?;
        let recheck_peer = !matches!(action, Action::Offer | Action::RevokeAcknowledgement);
        let own = self.own.lane.as_ref();
        let lane = wire::apply(self.storage.approval, own, self.peer.lane.as_ref(), action)?;
        if Some(&lane) == own {
            return Ok(Outcome::AlreadyCurrent);
        }
        let files = lane.encode()?;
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
                self.storage.push(bare, &root, None)?;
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
        // A checked own push cannot detect a moved peer ref. Recheck the
        // exact counterpart immediately before spending its acknowledgement
        // or active revision. GitHub cannot CAS across two repositories.
        if recheck_peer
            && self.storage.read(other(self.storage.approval.side))?.tip != self.peer.tip
        {
            return Err(Error::RefMoved);
        }
        self.storage.push(bare, &next, Some(&tip))?;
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
    if routes.len() > MAX_ROUTES
        || routes.iter().any(|entry| {
            entry.mode != Mode::Tree || Revision::try_from(entry.name.clone()).is_err()
        })
    {
        return Err("invalid or excessive REQ route directories".into());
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
            wire::MAX_MANIFEST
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
