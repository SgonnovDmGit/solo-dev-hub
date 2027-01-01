use super::*;
use crate::sync::edit_clocks::{check_clock_parents, read_worktree_file, value_hash, MAX_BYTES};
use std::fs;

struct Side<'a> {
    git: &'a GitBinary,
    repo: &'a Repository,
    root: &'a Path,
    prefix: String,
    view: Option<&'a Snapshot>,
    staged: BTreeSet<String>,
}

impl<'a> Side<'a> {
    fn open(
        git: &'a GitBinary,
        repo: &'a Repository,
        peer: &Repository,
        kind: &str,
        view: Option<&'a Snapshot>,
    ) -> Result<Self, String> {
        let root = Path::new(repo.local_path.as_deref().ok_or("no checkout")?);
        let prefix = format!("docs/InOutBox/{kind}/{}/", peer.canonical_folder_name());
        let staged = if is_git_repo(root) {
            closure::staged(git, root, std::slice::from_ref(&prefix))?
        } else {
            BTreeSet::new()
        };
        Ok(Self {
            git,
            repo,
            root,
            prefix,
            view,
            staged,
        })
    }

    fn path(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    fn disk(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
        let path = self.path(name);
        check_clock_parents(self.root, &path)?;
        read_worktree_file(self.root, &path, Some(MAX_BYTES))
    }

    fn read(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
        match self.view {
            Some(s) => Ok(s.files.get(&self.path(name)).cloned()),
            None => self.disk(name),
        }
    }

    fn held(&self, name: &str) -> bool {
        self.view.is_some_and(|s| s.held.contains(&self.path(name)))
    }

    fn names(&self) -> Result<BTreeSet<String>, String> {
        if let Some(s) = self.view {
            return Ok(s
                .files
                .keys()
                .chain(&s.deleted)
                .filter_map(|p| p.strip_prefix(&self.prefix).map(str::to_owned))
                .collect());
        }
        let mut names = BTreeSet::new();
        let mut stack = vec![String::new()];
        while let Some(dir) = stack.pop() {
            let entries = match fs::read_dir(self.root.join(self.path(&dir))) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.to_string()),
            };
            for entry in entries {
                let entry = entry.map_err(|e| e.to_string())?;
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if !component(&name) || name.ends_with(".ack") {
                    continue;
                }
                let ty = entry.file_type().map_err(|e| e.to_string())?;
                if ty.is_dir() {
                    stack.push(format!("{dir}{name}/"));
                }
                if ty.is_file() {
                    names.insert(format!("{dir}{name}"));
                }
            }
        }
        Ok(names)
    }

    // A rejected push leaves a local SDH commit ahead of the pinned ref.
    // Only a pending delivery on the same published revision may replace
    // those bytes. The final push still checks every path in the range.
    fn retry_writer(&self, s: &Snapshot, rel: &str, old: Option<&[u8]>) -> Result<bool, String> {
        let Some(branch) = s.writer_branch() else {
            return Ok(false);
        };
        let Some(base) = s.tips.get(branch) else {
            return Ok(false);
        };
        let Some(head) = git_sync::rev_parse(self.git, self.root, "HEAD")? else {
            return Ok(false);
        };
        if current_branch(self.git, self.root)?.as_ref() != Some(branch)
            || !repo_ready(self.git, self.root)
            || require_committed_worktree_marker(self.git, self.root).is_err()
            || !git_sync::is_ancestor(self.git, self.root, base, &head)?
            || !commits_are_ours(self.git, self.root, &head, Some(base), false, false)?
        {
            return Ok(false);
        }
        let bytes = git_sync::show_file_capped(self.git, self.root, &head, rel, MAX_BYTES as u64)?;
        Ok(bytes.as_deref() == old)
    }

    // Never claim an unrelated file merely because its basename matches.
    fn install(
        &self,
        db: &AppDb,
        from: &Side<'_>,
        name: &str,
        key: &str,
        bytes: Option<&[u8]>,
        out: &mut PeerChannelOutcome,
    ) -> Result<bool, String> {
        let rel = self.path(name);
        let response_copy = name.ends_with(".response.md") && key.starts_with("reply/");
        if self.staged.contains(&rel) || (self.held(name) && !response_copy) {
            return Ok(false);
        }
        let old = self.disk(name)?;
        let claim = db
            .peer_delivery_sha(from.repo.id, self.repo.id, key)
            .map_err(|e| e.to_string())?;
        let owned = old.as_deref().is_some_and(|v| Some(value_hash(v)) == claim);
        let intent = format!(
            "inoutbox_replica/{}/{}/{}",
            from.repo.id,
            self.repo.id,
            value_hash(rel.as_bytes())
        );
        let proof = |local: Option<&[u8]>| {
            let s = self.view?;
            Some(value_hash(
                serde_json::json!([
                    from.root,
                    self.root,
                    self.repo.github_name,
                    self.repo.project_id,
                    db.github_login(),
                    s.writer_branch(),
                    s.clocks.get(&rel),
                    s.files.get(&rel).map(|v| value_hash(v)),
                    local.map(value_hash)
                ])
                .to_string()
                .as_bytes(),
            ))
        };
        let pending = if self.view.is_some() && claim.is_some() {
            db.get_setting(&intent).map_err(|e| e.to_string())?
        } else {
            None
        };
        let retry =
            pending.is_some() && pending == proof(old.as_deref()) && (owned || old.is_none());
        if self.held(name) && !owned {
            return Ok(false);
        }
        let path = self.root.join(&rel);
        if old.as_deref() == bytes {
            // A previous pass may have copied the file and lost the writer
            // slot before committing. Equal bytes alone do not prove ownership.
            if let Some(s) = self.view {
                if s.files.get(&rel) == old.as_ref() {
                    if pending.is_some() {
                        db.delete_setting(&intent).map_err(|e| e.to_string())?;
                        if old.is_none() {
                            db.drop_peer_delivery(from.repo.id, self.repo.id, key)
                                .map_err(|e| e.to_string())?;
                        }
                    }
                } else if retry {
                    out.writes.push((self.repo.id, rel, bytes.map(value_hash)));
                }
            }
            return Ok(true);
        }
        if let Some(s) = self.view {
            if !s.writable(self.git, self.root)
                && !(retry && self.retry_writer(s, &rel, old.as_deref())?)
            {
                let reason = holds::checkout(self.git, self.root, s);
                holds::set(self.repo.id, About::Checkout, reason);
                return Ok(false);
            }
            // A different version has already arrived through Git or the
            // checkout contains an uncommitted edit. Neither is disposable.
            if let Some(published) = s.files.get(&rel) {
                if !retry && (old.as_ref() != Some(published) || !owned) {
                    return Ok(false);
                }
            }
        }
        if old.is_some() && !owned {
            return Ok(false);
        }
        let stamp = proof(bytes);
        if let Some(bytes) = bytes {
            let parent = path.parent().ok_or("missing InOutBox directory")?;
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
            tmp.write_all(bytes).map_err(|e| e.to_string())?;
            if self.disk(name)? != old {
                return Ok(false);
            }
            if old.is_some() {
                tmp.persist(&path).map_err(|e| e.to_string())?;
            } else {
                tmp.persist_noclobber(&path).map_err(|e| e.to_string())?;
            }
            db.record_peer_delivery(from.repo.id, self.repo.id, key, &value_hash(bytes))
                .map_err(|e| e.to_string())?;
            out.writes
                .push((self.repo.id, rel, Some(value_hash(bytes))));
            out.copied += 1;
        } else if owned && self.disk(name)? == old {
            fs::remove_file(&path).map_err(|e| e.to_string())?;
            if self.view.is_none() {
                db.drop_peer_delivery(from.repo.id, self.repo.id, key)
                    .map_err(|e| e.to_string())?;
            }
            out.writes.push((self.repo.id, rel, None));
            out.pruned += 1;
        }
        if let Some(stamp) = stamp {
            db.set_setting(&intent, &stamp).map_err(|e| e.to_string())?;
        }
        Ok(true)
    }
}

fn deliver(
    db: &AppDb,
    from: &Side<'_>,
    to: &Side<'_>,
    name: &str,
    held: &BTreeSet<String>,
    out: &mut PeerChannelOutcome,
) -> Result<(), String> {
    let body = from.read(name)?;
    let Some(bytes) = body.as_deref() else {
        if from.view.map_or_else(
            || from.root.join(&from.prefix).is_dir(),
            |s| s.deleted.contains(&from.path(name)),
        ) {
            to.install(db, from, name, name, None, out)?;
        }
        return Ok(());
    };
    let reply = ReqName::parse(name).map(|n| n.files()[1].clone());
    let revision = from
        .view
        .and_then(|s| s.clocks.get(&from.path(name)))
        .map(closure::reply_revision);
    let observe = |answer: Option<&[u8]>, delivering: bool| {
        let Some(revision) = revision.as_deref() else {
            return Ok(false);
        };
        closure::observe_reply(
            db,
            from.repo,
            to.repo,
            &to.path(name),
            revision,
            answer,
            delivering,
        )
    };
    let replacing = to.disk(name)?.as_deref() != Some(bytes);
    if let Some(response) = reply.as_deref() {
        if replacing && to.view.is_none() {
            observe(to.disk(response)?.as_deref(), true)?;
        }
    }
    if !to.install(db, from, name, name, Some(bytes), out)? {
        return Ok(());
    }
    let Some(reply) = reply else { return Ok(()) };
    let answer = to.read(&reply)?;
    let bound = if let Some(target) = to.view {
        crate::sync::reply_proof::verified(
            db,
            from.repo,
            to.repo,
            name,
            bytes,
            from.view.and_then(|s| s.clocks.get(&from.path(name))),
            target.clocks.get(&to.path(name)),
            target.clocks.get(&to.path(&reply)),
            true,
        )
    } else {
        observe(answer.as_deref(), false)?
    };
    if let Some(answer) = answer.filter(|_| bound && !held.contains(&reply) && !to.held(&reply)) {
        if from.read(name)?.as_deref() == Some(bytes)
            && !from.staged.contains(&from.path(name))
            && from.disk(name)?.as_deref().is_none_or(|v| v == bytes)
        {
            from.install(
                db,
                to,
                &reply,
                &format!("reply/{reply}"),
                Some(&answer),
                out,
            )?;
        }
    }
    Ok(())
}

pub(super) fn mirror(
    db: &AppDb,
    git: &GitBinary,
    a: &Repository,
    b: &Repository,
    sa: Option<&Snapshot>,
    sb: Option<&Snapshot>,
    held: &BTreeSet<String>,
    remote: bool,
    out: &mut PeerChannelOutcome,
) {
    let mut run = || -> Result<(), String> {
        let from = Side::open(git, a, b, "outbox", sa)?;
        let to = Side::open(git, b, a, "inbox", sb)?;
        let mut names = from.names()?;
        if from.view.is_none() && from.root.join(&from.prefix).is_dir() {
            names.extend(
                db.peer_delivery_names(a.id, b.id)
                    .map_err(|e| e.to_string())?,
            );
        }
        for name in names {
            if held.contains(&name)
                || !channel_artifact(&name)
                || from.held(&name)
                || to.held(&name)
                || name.ends_with(".response.md")
                || (name.ends_with(".done.md")
                    && (name.starts_with("NOTE-") || name.starts_with("HANDOFF-")))
                || name
                    .split('/')
                    .any(|n| !component(n) || n.ends_with(".ack"))
                || ReqName::from_marker(&name).is_some()
                || (remote && remote_req_artifact(&name))
            {
                continue;
            }
            if let Err(e) = deliver(db, &from, &to, &name, held, out) {
                if is_chronology_wait(&e) {
                    eprintln!("[inoutbox] {e}");
                } else {
                    out.errors
                        .push(SyncIssue::new(Code::PeerChannelFailed, name).detail(e));
                }
            }
        }
        Ok(())
    };
    if let Err(e) = run() {
        out.errors
            .push(SyncIssue::new(Code::PeerChannelFailed, a.display_name()).detail(e));
    }
}
