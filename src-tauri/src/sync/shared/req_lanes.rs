//! Checked, exact-file publication for installed remote REQ routes. Neither
//! the whole lane directory nor its control descriptors are normal add scopes.
use super::*;
use crate::sync::edit_clocks::{ClockEntry, ClockLedger, FILE_KEY};
use sha2::{Digest, Sha256};

pub(in crate::sync) const CONTROL: &str = ".sdh/remote-req";
const RETIREMENTS: &str = ".sdh/remote-req-retirements";
pub(in crate::sync) const DOCS: &str = "docs/remote-req";
pub(super) const SUBJECT: &str = "chore(sdh-sync): publish remote req lane";
const CONSENT_TRAILER: &str = "SDH-REQ-Consent: ";

pub(in crate::sync) fn retirement_path(generation: uuid::Uuid, sender: bool) -> String {
    // Both directions share a generation. Domain separation keeps an
    // unpublished retirement from fencing the other control path.
    let direction = if sender { "sender" } else { "recipient" };
    let key = Sha256::digest(format!(
        "sdh remote req retirement v1 {direction} {generation}"
    ));
    format!("{RETIREMENTS}/{key:x}.json")
}

fn is_protocol_path(path: &str, directory: &str) -> bool {
    path.strip_prefix(directory)
        .and_then(|tail| tail.strip_prefix('/'))
        .and_then(|file| file.strip_suffix(".json"))
        .is_some_and(|key| {
            key.len() == 64
                && key
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

pub(in crate::sync) fn control_content(
    git: &GitBinary,
    root: &Path,
    bytes: Vec<u8>,
) -> Result<FileContent, String> {
    // Control bytes are protocol data. Store them as a blob before
    // committing so path-specific Git clean filters cannot transform them.
    edit_history::committed_bytes(git, root, bytes, "100644")
}

pub(super) fn in_docs(path: &str) -> bool {
    path.starts_with("docs/remote-req/")
}

/// Historical proof recognizes exactly the one file's detached publication,
/// not a directory, control-file or unrelated edit claimed by its trailer.
pub(super) fn historical_delta(
    path: &str,
    changes: impl IntoIterator<Item = impl AsRef<str>>,
) -> bool {
    let Some(tail) = path.strip_prefix("docs/remote-req/") else {
        return false;
    };
    let mut components = tail.split('/');
    let (Some(kind @ ("inbox" | "outbox")), Some(key), Some(name), None) = (
        components.next(),
        components.next(),
        components.next(),
        components.next(),
    ) else {
        return false;
    };
    if key.len() != 64
        || !key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return false;
    }
    let base = name.strip_suffix(".response.md").or_else(|| {
        (kind == "outbox")
            .then(|| name.strip_suffix(".impl.md"))
            .flatten()
    });
    if crate::sync::topology::exchange::ReqName::new(
        &base.map_or_else(|| name.to_owned(), |base| format!("{base}.md")),
    )
    .is_err()
    {
        return false;
    }
    let clocks: BTreeSet<_> = edit_clocks::ledger_locations(path).collect();
    changes.into_iter().all(|changed| {
        let changed = changed.as_ref();
        changed == path || clocks.contains(changed)
    })
}

/// Recognize a detached lane edit only with its own compact, whole-file
/// journal. A clock-only delta is legitimate when copying a later stamp for
/// identical bytes; it still has to prove the exact document in this tree.
pub(super) fn transport_delta(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    paths: &[String],
) -> Result<bool, String> {
    let document = if let Some(path) = paths.iter().find(|p| in_docs(p)) {
        path.clone()
    } else {
        let [clock] = paths else { return Ok(false) };
        if !edit_clocks::is_compact_address(clock) {
            return Ok(false);
        }
        let Some(bytes) =
            git_sync::show_file_capped(git, root, tip, clock, edit_clocks::MAX_BYTES as u64)?
        else {
            return Ok(false);
        };
        ClockLedger::parse_at(&bytes, clock)?.file
    };
    if !historical_delta(&document, paths) {
        return Ok(false);
    }
    let compact = edit_clocks::compact_ledger_path(&document)?;
    if !paths.iter().any(|p| p == &compact) || paths.iter().any(|p| p != &document && p != &compact)
    {
        return Ok(false);
    }
    transport_pair(git, root, tip, &document)
}

fn transport_pair(git: &GitBinary, root: &Path, tip: &str, path: &str) -> Result<bool, String> {
    let (oid, journal) = pinned_mirror_file(git, root, tip, path)?;
    let Some(journal) =
        journal.filter(|l| l.format == edit_clocks::COMPACT_FORMAT_VERSION && l.entries.len() == 1)
    else {
        return Ok(false);
    };
    let now = unix_now();
    let clock = if let Some(oid) = &oid {
        let bytes = git_sync::blob_capped(git, root, oid, 256 * 1024)?;
        journal.live_stamp(FILE_KEY, &bytes, now)
    } else {
        journal.tombstone(FILE_KEY, now)
    };
    Ok(clock.is_some())
}

/// A two-parent transport merge may carry an exact pair already present in
/// the checked first parent; it may not synthesize its own route edit.
pub(super) fn inherited_transport_pair(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    parent: &str,
    path: &str,
) -> Result<bool, String> {
    if !historical_delta(path, [path]) {
        return Ok(false);
    }
    let location = edit_clocks::compact_ledger_path(path)?;
    let diff = git_bytes(
        git,
        root,
        &[
            "--literal-pathspecs",
            "diff-tree",
            "--name-only",
            "--no-renames",
            "-r",
            parent,
            tip,
        ],
        &[path.into(), location],
    )?;
    Ok(diff.is_empty() && transport_pair(git, root, tip, path)?)
}

pub(super) fn changes_checkout_artifact(
    git: &GitBinary,
    root: &Path,
    old: &str,
    new: &str,
) -> Result<bool, String> {
    if std::fs::symlink_metadata(root.join(DOCS)).is_err() {
        return Ok(false);
    }
    let paths = git_bytes(
        git,
        root,
        &[
            "--literal-pathspecs",
            "diff-tree",
            "--name-only",
            "--no-renames",
            "-r",
            "-z",
            old,
            new,
        ],
        &[DOCS.into()],
    )?;
    Ok(split_nul(&paths).iter().any(|p| historical_delta(p, [p])))
}

pub(in crate::sync) struct Snapshot<'a> {
    pub git: &'a GitBinary,
    pub root: &'a Path,
    pub login: String,
    pub branch: String,
    pub dev: String,
    pub head: String,
    pub tips: BTreeMap<String, String>,
    slug: String,
    published: maintenance::PublishedChronology,
}

#[derive(Clone)]
pub(in crate::sync) struct Pair {
    pub text: Option<Vec<u8>>,
    pub clock: Option<ClockEntry>,
}

impl Pair {
    pub fn newer_than(&self, prior: &Self) -> bool {
        match (&self.clock, &prior.clock) {
            (Some(a), Some(b)) => a != b && edit_clocks::pick_winner(a, b) == a,
            (Some(_), None) => true,
            _ => false,
        }
    }
}

impl<'a> Snapshot<'a> {
    /// Called from ordinary project sync, under its per-repo policy lock.
    pub fn fetch(
        db: &AppDb,
        git: &'a GitBinary,
        repo: &Repository,
        root: &'a Path,
        login: &str,
    ) -> Result<Self, String> {
        let slug = repo
            .github_name
            .clone()
            .ok_or("remote REQ writer has no GitHub identity")?;
        let configured = git_sync::origin_url_of_worktree_root(git, root)?;
        if !crate::git_ops::remote_matches_github(&configured, &slug) {
            return Err("remote REQ checkout is not the registered writer worktree".into());
        }
        maintenance::verify_bound_origin(git, root, &slug)?;
        verify_req_sender_checkout(git, root, repo)?;
        git_sync::fetch_shared_heads(git, root).map_err(|e| e.to_string())?;
        let head = git_sync::rev_parse(git, root, "HEAD")?.ok_or("missing HEAD")?;
        let published = maintenance::require_published_at(db, git, repo, root, &head)?;
        if !published.origin.compact() {
            return Err("shared remote REQ awaits verified compact file chronology".into());
        }
        let tips = maintenance::pin_enrolled(git, root, &published.structure)?;
        if !tips.values().eq(published.heads.iter()) {
            return Err("enrolled refs moved during remote REQ proof".into());
        }
        let branch = current_branch(git, root)?.ok_or("detached remote REQ checkout")?;
        let dev = published.structure.main.dev_branch.clone();
        let enrolled = (branch == dev && ss::logins_equal(login, &published.structure.main.login))
            || published
                .structure
                .participants
                .iter()
                .any(|p| branch == p.branch && ss::logins_equal(login, &p.login));
        if !enrolled {
            return Err(
                "use the branch enrolled to the current GitHub account for remote REQ".into(),
            );
        }
        Ok(Self {
            git,
            root,
            slug,
            login: login.into(),
            branch,
            dev,
            head,
            tips,
            published,
        })
    }

    pub fn own_tip(&self) -> &str {
        &self.tips[&self.branch]
    }

    pub fn owner_tip(&self) -> &str {
        &self.tips[&self.dev]
    }

    pub fn is_owner(&self) -> bool {
        self.branch == self.dev
    }

    pub fn verify_pins(&self) -> Result<(), String> {
        maintenance::verify_bound_origin(self.git, self.root, &self.slug)?;
        git_sync::fetch_shared_heads(self.git, self.root).map_err(|e| e.to_string())?;
        self.check_local_pins()
    }

    pub fn check_local_pins(&self) -> Result<(), String> {
        maintenance::verify_bound_origin(self.git, self.root, &self.slug)?;
        if current_branch(self.git, self.root)?.as_deref() != Some(&self.branch)
            || git_sync::rev_parse(self.git, self.root, "HEAD")?.as_deref() != Some(&self.head)
            || maintenance::pin_enrolled(self.git, self.root, &self.published.structure)?
                != self.tips
            || !repo_ready(self.git, self.root)
        {
            return Err("remote REQ authority changed during checked sync; retry".into());
        }
        Ok(())
    }

    pub fn read_blob(&self, tip: &str, path: &str, cap: u64) -> Result<Option<Vec<u8>>, String> {
        // Asking for the exact path without recursion exposes directories
        // and gitlinks too; they cannot stand for an artifact or descriptor.
        self.check_tree_parents(tip, path)?;
        let output = git_bytes(
            self.git,
            self.root,
            &["--literal-pathspecs", "ls-tree", "-z", tip],
            &[path.into()],
        )?;
        let listed = split_nul(&output);
        let [record] = listed.as_slice() else {
            return if listed.is_empty() {
                Ok(None)
            } else {
                Err(format!("{path}: ambiguous Git path"))
            };
        };
        let (meta, actual) = record.split_once('\t').ok_or("invalid Git tree record")?;
        let mut words = meta.split(' ');
        let (Some("100644" | "100755"), Some("blob"), Some(oid)) =
            (words.next(), words.next(), words.next())
        else {
            return Err(format!("{path}: expected an exact regular Git file"));
        };
        if actual != path {
            return Err(format!("{path}: expected an exact Git path"));
        }
        git_sync::blob_capped(self.git, self.root, oid, cap).map(Some)
    }

    fn check_tree_parents(&self, tip: &str, path: &str) -> Result<(), String> {
        let parents: Vec<_> = path
            .match_indices('/')
            .map(|(i, _)| path[..i].to_owned())
            .collect();
        if parents.is_empty() {
            return Err("remote REQ is not a scoped Git path".into());
        }
        // `ls-tree` with nested pathspecs can omit explicitly named parent
        // trees, but emits non-tree blockers if they exist at those paths.
        let out = git_bytes(
            self.git,
            self.root,
            &["--literal-pathspecs", "ls-tree", "-t", "-z", tip],
            &parents,
        )?;
        for record in split_nul(&out) {
            let (meta, path) = record.split_once('\t').ok_or("invalid Git tree record")?;
            if parents.iter().any(|p| p == path) && !meta.starts_with("040000 tree ") {
                return Err(format!(
                    "{path}: remote REQ Git ancestor is not a directory"
                ));
            }
        }
        Ok(())
    }

    pub fn paths(&self, tip: &str, dir: &str) -> Result<Vec<String>, String> {
        let out = git_bytes(
            self.git,
            self.root,
            &[
                "--literal-pathspecs",
                "ls-tree",
                "-r",
                "-z",
                "--name-only",
                tip,
            ],
            &[dir.into()],
        )?;
        Ok(split_nul(&out))
    }

    pub fn pair(&self, tip: &str, path: &str, cap: u64) -> Result<Pair, String> {
        let text = self.read_blob(tip, path, cap)?;
        let (oid, ledger) = pinned_mirror_file(self.git, self.root, tip, path)?;
        if oid.is_some() != text.is_some() {
            return Err(format!("{path}: invalid committed remote REQ path"));
        }
        let now = unix_now();
        let Some(ledger) = ledger else {
            return Ok(Pair { text, clock: None });
        };
        let clock = match text.as_deref() {
            Some(bytes) => ledger.live_stamp(FILE_KEY, bytes, now),
            None => ledger.tombstone(FILE_KEY, now),
        }
        .ok_or_else(|| format!("{path}: remote REQ bytes do not match their shared file clock"))?;
        verify_recovered_input_with_proofs(
            self.git,
            self.root,
            tip,
            &self.published.marker,
            vec![path.into()],
            &self.published.structure,
            &self.published.origin,
            &self.published.heads,
        )?;
        Ok(Pair {
            text,
            clock: Some(clock.clone()),
        })
    }

    pub fn unstaged(&self, path: &str) -> Result<(), String> {
        let mut paths = vec![path.into()];
        paths.extend(edit_clocks::ledger_locations(path));
        if !super::super::local_req_closure::staged(self.git, self.root, &paths)?.is_empty() {
            return Err(format!(
                "{path}: staged remote REQ edits must be resolved first"
            ));
        }
        Ok(())
    }

    /// A clean checkout can differ byte-for-byte from its blob (e.g. Git for
    /// Windows `core.autocrlf`). Do not stamp such a materialization as a new
    /// participant edit. Git only decides whether it is dirty; bytes sent by
    /// the exchange still come from the checked commit.
    pub fn clean_path(&self, path: &str) -> Result<bool, String> {
        let out = git_bytes(
            self.git,
            self.root,
            &[
                "--literal-pathspecs",
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                &self.head,
            ],
            &[path.into()],
        )?;
        Ok(out.is_empty())
    }

    /// Prove the original exact-file event, not the replication commit.
    /// A response is valid against the body installed in the author's parent,
    /// and renewal requires the original event to name the new consent.
    pub fn authored_in(
        &self,
        path: &str,
        cap: u64,
        consent: Option<uuid::Uuid>,
        against: Option<&str>,
    ) -> Result<bool, String> {
        self.authored_at(self.owner_tip(), path, cap, consent, against)
    }

    pub fn authored_at(
        &self,
        tip: &str,
        path: &str,
        cap: u64,
        consent: Option<uuid::Uuid>,
        against: Option<&str>,
    ) -> Result<bool, String> {
        let pair = self.pair(tip, path, cap)?;
        let Some(entry) = pair.clock.filter(|e| !e.del) else {
            return Ok(false);
        };
        let current = against.map(|body| self.pair(tip, body, cap)).transpose()?;
        let tips = self.tips.values().cloned().collect();
        let location = edit_clocks::compact_ledger_path(path)?;
        for commit in
            edit_history::scan(self.git, self.root, &tips, &[path.into(), location.clone()])?
        {
            let [parent] = commit.parents.as_slice() else {
                continue;
            };
            let mut source = stamp_src_marker(parent, path);
            source.insert(1, '2');
            if source != entry.src
                || !commit.changes.contains_key(path)
                || !commit.changes.contains_key(&location)
                || commit.subject != SUBJECT
            {
                continue;
            }
            if self.read_blob(&commit.oid, path, cap)? != pair.text {
                continue;
            }
            let (_, ledger) = pinned_mirror_file(self.git, self.root, &commit.oid, path)?;
            if ledger.and_then(|l| l.get(FILE_KEY).cloned()).as_ref() != Some(&entry) {
                continue;
            }
            if let Some(consent) = consent {
                let message = git_bytes(
                    self.git,
                    self.root,
                    &["show", "-s", "--format=%b", &commit.oid],
                    &[],
                )?;
                let mut trailers = std::str::from_utf8(&message)
                    .map_err(|e| e.to_string())?
                    .lines()
                    .filter_map(|line| line.strip_prefix(CONSENT_TRAILER));
                if trailers.next().and_then(|s| uuid::Uuid::parse_str(s).ok()) != Some(consent)
                    || trailers.next().is_some()
                {
                    continue;
                }
            }
            if let Some((body, current)) = against.zip(current.as_ref()) {
                let Some(clock) = current.clock.as_ref().filter(|e| !e.del) else {
                    return Ok(false);
                };
                let (blob, ledger) = pinned_mirror_file(self.git, self.root, parent, body)?;
                if blob.is_none()
                    || ledger.and_then(|l| l.get(FILE_KEY).cloned()).as_ref() != Some(clock)
                    || self.read_blob(parent, body, cap)? != current.text
                {
                    continue;
                }
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub fn changes(
        &self,
        path: &str,
        pair: &Pair,
        edit: Option<Option<Vec<u8>>>,
        out: &mut Vec<FileChange>,
    ) -> Result<(), String> {
        let compact = self.published.origin.compact();
        let target = self.own_tip();
        let (text, entry) = match edit {
            Some(text) => {
                if text == pair.text {
                    return Ok(());
                }
                let mut src = stamp_src_marker(target, path);
                src.insert(1, '2');
                let mut ledger = ClockLedger::new(path);
                // A proved local edit must beat its own parent, including a
                // same-second edit or a close following participant delivery.
                let time = pair
                    .clock
                    .as_ref()
                    .map_or(unix_now(), |e| unix_now().max(e.t.saturating_add(1)));
                crate::sync::clock_stamp::stamp_whole_file_change(
                    pair.text.as_deref(),
                    text.as_deref(),
                    &mut ledger,
                    time,
                    &src,
                );
                (
                    text,
                    ledger
                        .get(FILE_KEY)
                        .cloned()
                        .ok_or("empty remote REQ edit delta")?,
                )
            }
            None => (
                pair.text.clone(),
                pair.clock
                    .clone()
                    .ok_or("missing remote REQ replica proof")?,
            ),
        };
        let mut ledger = ClockLedger::new(path);
        if compact {
            ledger.format = edit_clocks::COMPACT_FORMAT_VERSION;
        }
        ledger.stamp(FILE_KEY, entry);
        let location = if compact {
            edit_clocks::compact_ledger_path(path)?
        } else {
            edit_clocks::encoded_ledger_path(path).unwrap_or_else(|| edit_clocks::ledger_path(path))
        };
        out.push(FileChange {
            rel_path: path.into(),
            content: text
                .map(|bytes| edit_history::committed_bytes(self.git, self.root, bytes, "100644"))
                .transpose()?,
        });
        out.push(FileChange {
            rel_path: location.into(),
            content: Some(edit_history::committed_bytes(
                self.git,
                self.root,
                ledger.serialize()?.into_bytes(),
                "100644",
            )?),
        });
        Ok(())
    }

    pub fn publish(
        &self,
        changes: &[FileChange],
        scope: Vec<String>,
        consent: Option<uuid::Uuid>,
        fence: &mut git_sync::PushSpawn<'_>,
    ) -> Result<Option<String>, String> {
        if changes.is_empty() {
            return Ok(None);
        }
        let paths: Vec<_> = changes
            .iter()
            .map(|change| {
                change
                    .rel_path
                    .to_str()
                    .ok_or("invalid remote REQ publication path")
            })
            .collect::<Result<_, _>>()?;
        match scope.as_slice() {
            [] if self.is_owner() && paths.len() == 1 && is_protocol_path(paths[0], CONTROL) => {}
            [path] if historical_delta(path, &paths) => self.unstaged(path)?,
            _ => {
                return Err(
                    "attempted publication outside the exact remote REQ managed scope".into(),
                )
            }
        }
        for path in &paths {
            self.check_tree_parents(self.own_tip(), path)?;
        }
        let (_, body) = commit_message(&self.login);
        let consent = consent.map_or_else(String::new, |id| format!("\n{CONSENT_TRAILER}{id}"));
        let Some(next) = git_sync::commit_files_onto_rev(
            self.git,
            self.root,
            self.own_tip(),
            changes,
            &format!("{SUBJECT}\n\n{body}{consent}"),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )?
        else {
            return Ok(None);
        };
        if !scope.is_empty() {
            verify_recovered_input_with_proofs(
                self.git,
                self.root,
                &next,
                &self.published.marker,
                scope.clone(),
                &self.published.structure,
                &self.published.origin,
                &self.published.heads,
            )?;
        }
        self.verify_pins()?;
        let result = git_sync::push_refs_checked_at_spawn(
            self.git,
            self.root,
            REMOTE,
            &[(&next, &self.branch, Some(self.own_tip()))],
            &mut |command| {
                self.check_local_pins()?;
                for path in &scope {
                    self.unstaged(path)?;
                }
                fence(command)
            },
        )
        .map_err(|(sent, err)| {
            if sent {
                format!("remote REQ shared push already dispatched; refetch before retry: {err}")
            } else {
                err.to_string()
            }
        })?;
        maintenance::check_push_results(1, &result)?;
        Ok(Some(next))
    }

    /// An edited draft at the *same* path obstructs ordinary FF even
    /// when its bytes were just published. Move only this already-proved
    /// file out of the way, keeping a durable copy until Git installs it.
    /// Contested/staged content and unrelated files are never relocated.
    pub fn adopt_draft(&self, next: &str, path: &str, bytes: &[u8]) -> Result<(), String> {
        if git_sync::rev_parse(self.git, self.root, "HEAD")?.as_deref() != Some(&self.head)
            || current_branch(self.git, self.root)?.as_deref() != Some(&self.branch)
            || !git_sync::is_ancestor(self.git, self.root, &self.head, next)?
        {
            return Ok(());
        }
        let read = |root: &Path, path: &str| {
            edit_clocks::read_worktree_file(root, path, Some(bytes.len()))
        };
        self.unstaged(path)?;
        if self.read_blob(next, path, bytes.len() as u64)?.as_deref() != Some(bytes)
            || read(self.root, path)?.as_deref() != Some(bytes)
        {
            return Err("published remote REQ draft changed before local checkout adoption".into());
        }
        let Some(bound) = git_sync::transport::checkout(self.git, self.root, &self.branch)? else {
            return Err("remote REQ branch no longer has a bound checkout".into());
        };
        if bound.canonicalize().map_err(|e| e.to_string())?
            != self.root.canonicalize().map_err(|e| e.to_string())?
        {
            return Err("remote REQ branch checkout changed during draft publication".into());
        }
        let gitdir = git_sync::transport::git_path(self.git, self.root, "--absolute-git-dir")?;
        let backup = tempfile::Builder::new()
            .prefix("sdh-remote-req-draft-")
            .tempdir_in(gitdir)
            .map_err(|e| e.to_string())?;
        let original = self.root.join(path);
        let saved = backup.path().join("draft");
        std::fs::rename(&original, &saved).map_err(|e| e.to_string())?;
        let install = (|| {
            self.unstaged(path)?;
            if read(backup.path(), "draft")?.as_deref() != Some(bytes) {
                return Err("remote REQ draft changed while preserving it".into());
            }
            git_sync::transport::install_current(
                self.git,
                self.root,
                &self.branch,
                &self.head,
                next,
            )
        })();
        if install.as_ref().is_ok_and(|ok| *ok) {
            return Ok(());
        }
        let why = install
            .err()
            .unwrap_or_else(|| "branch changed during checkout adoption".into());
        if edit_clocks::check_clock_parents(self.root, path).is_ok()
            && std::fs::hard_link(&saved, &original).is_ok()
        {
            return Err(why);
        }
        let retained = backup.keep();
        Err(format!(
            "{why}; exact remote REQ draft retained at {}",
            retained.display()
        ))
    }
}


/// Revocation-only owner authority: the DB-pinned trusted dev branch and
/// its fetched remote tip. Source withdrawal never depends on compact
/// chronology, participant document history, an enrolled checkout branch
/// or HEAD, so a disabled share, an owner checkout on another branch or a
/// missing compact chronology cannot strand active consent. The origin
/// authority checks are preserved and the push is leased on the fetched
/// tip, so a concurrent move of the owner ref is a retry, not a silent
/// overwrite.
pub(in crate::sync) struct OwnerRef<'a> {
    git: &'a GitBinary,
    root: &'a Path,
    slug: String,
    dev: String,
    tip: String,
    deadline: std::time::Instant,
}

impl<'a> OwnerRef<'a> {
    /// Returns `Ok(None)` when no control could ever have been published:
    /// the repo never completed owner enrollment and is not enrolled now. A missing
    /// dev ref after a successful fetch means the branch itself is gone,
    /// which satisfies withdrawal the same way. An enrolled repo whose pin
    /// is not written yet is a retry, never a silent skip.
    pub fn fetch(
        db: &AppDb,
        git: &'a GitBinary,
        repo: &Repository,
        root: &'a Path,
        deadline: std::time::Instant,
    ) -> Result<Option<Self>, String> {
        let slug = repo
            .github_name
            .clone()
            .ok_or("remote REQ writer has no GitHub identity")?;
        let configured = git_sync::origin_url_of_worktree_root(git, root)?;
        if !crate::git_ops::remote_matches_github(&configured, &slug) {
            return Err("remote REQ checkout is not the registered writer worktree".into());
        }
        // The owner branch resolves strictly from evidence of owner
        // publication: the owner's own publication record, the contributor
        // trust-on-first-use pin, or — while sharing is still on — the
        // enrolled owner's own autocommit branch, the same fallback the
        // ordinary source path uses. The pending-disable marker is not
        // evidence here: it can name a participant branch with a deletion
        // push outstanding, not the owner ref. Evidence read failures are
        // authority failures, never an empty answer. Conflicting evidence
        // is an error, never a guess.
        let import = crate::sync::shared_structure::read_shared_import_strict(db, repo.id)?;
        let state = db.get_shared_state(repo.id).map_err(|e| e.to_string())?;
        let mut evidence: Vec<String> = Vec::new();
        for candidate in [
            import.published_owner_branch.clone(),
            import.pinned_dev_branch.clone(),
        ]
        .into_iter()
        .flatten()
        {
            if !evidence.iter().any(|seen| same_branch(seen, &candidate)) {
                evidence.push(candidate);
            }
        }
        let dev: String = match evidence.as_slice() {
            [dev] => dev.clone(),
            [] => {
                if state.shared_mode {
                    if let Some(branch) = super::own_branch_of(db, repo.id) {
                        branch
                    } else {
                        return Err(
                            "shared enrollment has no trusted owner pin yet; retry".into()
                        );
                    }
                } else if import.disabling.is_some() || !import.disabling_branches.is_empty() {
                    // A pending-disable marker is direct evidence of
                    // outstanding remote cleanup: switch-off clears the mode
                    // before the deletion push lands, so an owner branch may
                    // still exist remotely even though local publication
                    // evidence is already gone. Absence here would certify a
                    // withdrawal that was never observed — retry instead.
                    return Err(
                        "shared disable is still pending remote cleanup; retry".into()
                    );
                } else {
                    return Ok(None);
                }
            }
            _ => {
                return Err(format!(
                    "conflicting remote REQ owner branch evidence: {}",
                    evidence.join(" vs ")
                ))
            }
        };
        maintenance::verify_bound_origin(git, root, &slug)?;
        // Lightweight existence check first, with no object transfer: a
        // verifiably absent owner branch satisfies withdrawal the same way
        // as a never-published one. Then exactly the one branch is fetched,
        // so the pass does not spend its authority window on unrelated
        // refs.
        let observation_deadline =
            || deadline.min(std::time::Instant::now() + git_sync::REVOCATION_OBSERVE_TIMEOUT);
        if git_sync::ls_remote_branch_until(git, root, "origin", &dev, observation_deadline())
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Ok(None);
        }
        git_sync::fetch_one_head_until(git, root, "origin", &dev, observation_deadline())
            .map_err(|e| e.to_string())?;
        let Some(tip) = git_sync::rev_parse(git, root, &remote_ref(&dev))? else {
            return Err(
                "remote REQ owner branch advertised but missing after fetch; retry".into(),
            );
        };
        Ok(Some(Self {
            git,
            root,
            slug,
            dev,
            tip,
            deadline,
        }))
    }

    /// Integration-fixture constructor: the tests seed the owner branch in
    /// an isolated local remote themselves and pin the exact tip the pass
    /// would have fetched, including deliberately stale leases for the
    /// two-installation convergence cases.
    #[cfg(test)]
    pub(in crate::sync) fn for_test(
        git: &'a GitBinary,
        root: &'a Path,
        slug: &str,
        dev: &str,
        tip: &str,
    ) -> Self {
        Self {
            git,
            root,
            slug: slug.into(),
            dev: dev.into(),
            tip: tip.into(),
            deadline: std::time::Instant::now() + git_sync::NET_TIMEOUT,
        }
    }

    fn check_tree_parents(&self, path: &str) -> Result<(), String> {
        let parents: Vec<_> = path
            .match_indices('/')
            .map(|(i, _)| path[..i].to_owned())
            .collect();
        if parents.is_empty() {
            return Err("remote REQ is not a scoped Git path".into());
        }
        let out = git_bytes(
            self.git,
            self.root,
            &["--literal-pathspecs", "ls-tree", "-t", "-z", self.tip.as_str()],
            &parents,
        )?;
        for record in split_nul(&out) {
            let (meta, path) = record.split_once('\t').ok_or("invalid Git tree record")?;
            if parents.iter().any(|p| p == path) && !meta.starts_with("040000 tree ") {
                return Err(format!(
                    "{path}: remote REQ Git ancestor is not a directory"
                ));
            }
        }
        Ok(())
    }

    /// Exact bytes of one file at the pinned owner tip, or `Ok(None)` when absent.
    pub fn read_blob(&self, path: &str, cap: u64) -> Result<Option<Vec<u8>>, String> {
        self.check_tree_parents(path)?;
        let output = git_bytes(
            self.git,
            self.root,
            &["--literal-pathspecs", "ls-tree", "-z", self.tip.as_str()],
            &[path.into()],
        )?;
        let listed = split_nul(&output);
        let [record] = listed.as_slice() else {
            return if listed.is_empty() {
                Ok(None)
            } else {
                Err(format!("{path}: ambiguous Git path"))
            };
        };
        let (meta, actual) = record.split_once('\t').ok_or("invalid Git tree record")?;
        let mut words = meta.split(' ');
        let (Some("100644" | "100755"), Some("blob"), Some(oid)) =
            (words.next(), words.next(), words.next())
        else {
            return Err(format!("{path}: expected an exact regular Git file"));
        };
        if actual != path {
            return Err(format!("{path}: expected an exact Git path"));
        }
        git_sync::blob_capped(self.git, self.root, oid, cap).map(Some)
    }

    /// Commit the replacement control or retirement marker onto the pinned
    /// owner tip and push it, leased on that tip. Origin authority and the unmoved owner ref
    /// are re-verified inside the spawn fence, after which the checked push
    /// result is the remote confirmation required for completion.
    pub fn publish_control(
        &mut self,
        path: &str,
        bytes: Vec<u8>,
        spawn: &mut git_sync::PushSpawn<'_>,
    ) -> Result<(), String> {
        if !is_protocol_path(path, CONTROL) && !is_protocol_path(path, RETIREMENTS) {
            return Err(
                "attempted revocation publication outside the remote REQ control scope".into(),
            );
        }
        self.check_tree_parents(path)?;
        let change = crate::git_sync::FileChange {
            rel_path: path.into(),
            content: Some(control_content(self.git, self.root, bytes)?),
        };
        let Some(next) = git_sync::commit_files_onto_rev(
            self.git,
            self.root,
            &self.tip,
            &[change],
            &format!("{SUBJECT}

revoke remote req consent"),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )?
        else {
            return Ok(());
        };
        let tip = self.tip.clone();
        let dev = self.dev.clone();
        let slug = self.slug.clone();
        let git = self.git;
        let root = self.root;
        let deadline = self
            .deadline
            .min(std::time::Instant::now() + git_sync::REVOCATION_PUSH_TIMEOUT);
        let result = git_sync::push_refs_checked_at_spawn_until(
            self.git,
            self.root,
            REMOTE,
            &[(&next, &self.dev, Some(self.tip.as_str()))],
            &mut |command| {
                maintenance::verify_bound_origin(git, root, &slug)?;
                if git_sync::rev_parse(git, root, &remote_ref(&dev))?.as_deref() != Some(tip.as_str()) {
                    return Err("remote REQ owner authority moved during withdrawal; retry".into());
                }
                if std::time::Instant::now() >= deadline {
                    return Err("remote REQ source withdrawal deadline elapsed; retry".into());
                }
                spawn(command)
            },
            Some(deadline),
        )
        .map_err(|(sent, err)| {
            if sent {
                format!("remote REQ withdrawal push already dispatched; refetch before retry: {err}")
            } else {
                err.to_string()
            }
        })?;
        maintenance::check_push_results(1, &result)?;
        // The confirmed push moved the owner ref: the lease base advances
        // with it, or a second deactivation in the same pass would verify
        // against the stale tip and never converge.
        self.tip = next;
        Ok(())
    }
}
