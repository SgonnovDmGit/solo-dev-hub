//! Per-project transport. A missing publication is not an empty directory.
//! Only the operation that fetched the refs can use them for a delivery.
use super::inoutbox::{snapshot, Snapshot};
use super::*;
use crate::sync::local_req_closure as closure;
use crate::sync::peer_channels::{center_lane_conflict, remote_req_artifact, PeerChannelOutcome};
use crate::sync::requirements::ReqName;
use crate::sync::{published_peers, topology::remote_req};

mod delivery;

type Routes = BTreeMap<i64, BTreeMap<i64, String>>;
type Writes = BTreeMap<String, Option<String>>;

fn routes(db: &AppDb, project: i64) -> Result<Routes, String> {
    let mut routes = Routes::new();
    let repos = db
        .list_repos_by_project(Some(project))
        .map_err(|e| e.to_string())?;
    let mut connect = |a: &Repository, b: &Repository| {
        if a.id == b.id
            || a.local_path.is_none()
            || b.local_path.is_none()
            || center_lane_conflict(db, a, b).is_some()
        {
            return;
        }
        for (local, peer) in [(a, b), (b, a)] {
            routes
                .entry(local.id)
                .or_default()
                .insert(peer.id, peer.canonical_folder_name());
        }
    };
    for repo in &repos {
        let vertical = db
            .vertical_inoutbox_neighbors(repo.id)
            .map_err(|e| e.to_string())?;
        let peers = db.peers_of_repo(repo.id).map_err(|e| e.to_string())?;
        for peer in peers.into_iter().chain(vertical) {
            connect(repo, &peer);
        }
    }
    Ok(routes)
}

pub(in crate::sync) fn connected(db: &AppDb, project: i64, id: i64) -> bool {
    routes(db, project).is_ok_and(|r| r.contains_key(&id))
}

#[derive(Default)]
pub(in crate::sync) struct Exchange {
    project: Option<i64>,
    routes: Routes,
    sources: BTreeMap<i64, Snapshot>,
    blocked: BTreeSet<i64>,
    neighbors: Vec<Repository>,
    applied: BTreeSet<(i64, i64)>,
    explicit: bool,
    writes: BTreeMap<i64, Writes>,
    /// Endpoints another operation held when a step needed them.
    pub(in crate::sync) busy: BTreeSet<i64>,
}

fn shared(db: &AppDb, repo: &Repository) -> bool {
    db.get_shared_state(repo.id).is_err() || closure::is_shared(Some(db), repo)
}

impl Exchange {
    pub(in crate::sync) fn prepare(
        &mut self,
        db: &AppDb,
        git: &GitBinary,
        project: i64,
        passes: &mut SharedSync,
        explicit: bool,
    ) -> Vec<SyncIssue> {
        self.project = Some(project);
        self.explicit = explicit;
        self.routes = match routes(db, project) {
            Ok(r) => r,
            Err(e) => {
                return vec![SyncIssue::lookup(lookup::PEERS, format!("#{project}")).detail(e)]
            }
        };
        let mut issues = Vec::new();
        for (&id, peers) in &self.routes {
            let Ok(repo) = db.get_repository(id) else {
                continue;
            };
            if !shared(db, &repo) {
                // A failed discovery probe of an ordinary clone (even a
                // local Git repo without origin) does not enrol that clone.
                // Keep unavailable guards and refused structures blocked.
                if !passes.handled.contains(&id)
                    || passes.passes.iter().any(|p| {
                        p.repo.id == id
                            && !p.net_ok
                            && p.role.is_none()
                            && p.structure.is_none()
                            && p.structure_refused.is_none()
                            && !p.cancelled
                            && p.root == Path::new(repo.local_path.as_deref().unwrap_or_default())
                    })
                {
                    continue;
                }
            }
            self.blocked.insert(id);
            let Ok(root) = repo_root(&repo) else { continue };
            let Some(login) = db.github_login() else {
                continue;
            };
            let scoped = git_sync::github::for_repo(git, db, &repo, &login);
            let pass = passes.passes.iter_mut().find(|p| p.repo.id == id);
            let extra = pass.is_none();
            let guard = specs_policy_guard(id);
            let Ok(_hold) = guard.try_lock() else {
                self.busy.insert(id);
                continue;
            };
            if let Some(pass) = pass.as_ref() {
                if !pass.net_ok
                    || !pass.fetched
                    || pass.cancelled
                    || pass.root != root
                    || pass.login != login
                    || pass.lifecycle_gen != Some(lifecycle_generation(id, &root))
                {
                    continue;
                }
            } else {
                // A peer or a Codex outside phase A needs read access, not
                // portfolio-wide enrollment, task publication or checkout FF.
                if passes.handled.contains(&id)
                    || git.too_old_for_shared().is_some()
                    || repo.project_id == Some(project)
                    || !is_shared_repo(db, id)
                {
                    continue;
                }
                let Some(gh) = repo.github_name.as_deref() else {
                    continue;
                };
                if maintenance::verify_origin_urls(&scoped, &root, gh).is_err()
                    || !net_slot(
                        NetKind::Fetch,
                        id,
                        &root,
                        if explicit {
                            Duration::ZERO
                        } else {
                            min_net_interval()
                        },
                    )
                {
                    continue;
                }
                if let Err(err) = git_sync::fetch_shared_heads(&scoped, &root) {
                    issues.push(repo_issue(Code::SharedFetchFailed, &repo).detail(err.to_string()));
                    continue;
                }
            }
            let mut source = match snapshot(db, &scoped, &repo, &root) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[inoutbox] #{id}: {e}");
                    if let Some(p) = pass {
                        if explicit && is_chronology_wait(&e) {
                            maintenance::defer_project(p, project);
                        }
                    } else if explicit && is_chronology_wait(&e) {
                        maintenance::defer_neighbor(&repo, &root, &login, project);
                    }
                    continue;
                }
            };
            let Some(writer) = source.writer_branch().cloned() else {
                continue;
            };
            let can_write = pass.as_ref().is_none_or(|p| {
                !p.halt
                    && !p.activation_hold
                    && !p.is_blocked(&writer)
                    && !p.detached_only.contains(&writer.to_ascii_lowercase())
                    && !p.stale_refused.contains(&writer.to_ascii_lowercase())
                    && matches!(p.role, Some(Role::Main | Role::Contributor))
            });
            let mut failed = false;
            if can_write {
                issues.extend(inoutbox_ignore_issues(db, &scoped, &repo));
                let mut attempted = BTreeSet::new();
                match publish_paths(
                    db,
                    &scoped,
                    &repo,
                    &root,
                    peers,
                    &source,
                    None,
                    explicit,
                    &mut attempted,
                ) {
                    Ok(Some(next)) => {
                        source = next;
                        if let Some(p) = pass {
                            p.committed = true;
                            p.force_push_slot |= explicit;
                        }
                        attempted.clear();
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("[inoutbox] #{id}: {e}");
                        // Do not let phase B re-dispatch an ambiguous push.
                        if let Some(p) = pass {
                            p.net_ok = false;
                        }
                        failed = true;
                        if !is_chronology_wait(&e) {
                            issues.push(repo_issue(Code::SharedPushFailed, &repo).detail(e));
                        }
                        if attempted.is_empty()
                            || source.recheck(db, &scoped, &repo, &root).is_err()
                        {
                            continue;
                        }
                    }
                }
                // A failed or deferred edit does not revoke the read proof
                // for independent documents on the same unchanged refs.
                source.held.extend(attempted);
            }
            if let Err(e) = source.record(db) {
                eprintln!("[inoutbox] #{id}: {e}");
                continue;
            }
            if extra && !failed && can_write {
                self.neighbors.push(repo);
            }
            self.sources.insert(id, source);
            self.blocked.remove(&id);
        }
        issues
    }

    pub(in crate::sync) fn publish_neighbors(
        &mut self,
        db: &AppDb,
        git: &GitBinary,
    ) -> Vec<SyncIssue> {
        let mut issues = Vec::new();
        for repo in &self.neighbors {
            let Some(writes) = self.writes.get(&repo.id) else {
                continue;
            };
            let guard = specs_policy_guard(repo.id);
            let Ok(_hold) = guard.try_lock() else {
                self.busy.insert(repo.id);
                continue;
            };
            let Some(login) = db.github_login() else {
                continue;
            };
            let Ok(root) = repo_root(repo) else { continue };
            let Some(project) = self.project else {
                continue;
            };
            let Ok(current) = routes(db, project) else {
                continue;
            };
            if current.get(&repo.id) != self.routes.get(&repo.id) {
                continue;
            }
            let scoped = git_sync::github::for_repo(git, db, repo, &login);
            issues.extend(inoutbox_ignore_issues(db, &scoped, repo));
            if let Err(e) = publish_paths(
                db,
                &scoped,
                repo,
                &root,
                &self.routes[&repo.id],
                &self.sources[&repo.id],
                Some(writes),
                self.explicit,
                &mut BTreeSet::new(),
            ) {
                eprintln!("[inoutbox] neighbor #{}: {e}", repo.id);
                if self.explicit && !is_chronology_wait(&e) {
                    issues.push(repo_issue(Code::SharedPushFailed, repo).detail(e));
                }
            }
        }
        issues
    }

    pub(in crate::sync) fn source(&self, id: i64) -> Option<&Snapshot> {
        self.sources.get(&id)
    }

    pub(in crate::sync) fn unavailable(&self, id: i64) -> bool {
        self.blocked.contains(&id)
    }

    pub(in crate::sync) fn manages(&self, id: i64) -> bool {
        self.unavailable(id) || self.sources.contains_key(&id)
    }

    pub(in crate::sync) fn applied(&self, a: i64, b: i64) -> bool {
        self.applied.contains(&(a.min(b), a.max(b)))
    }

    pub(in crate::sync) fn project_announcements(
        &self,
        db: &AppDb,
        git: &GitBinary,
        sender: &Repository,
        recipient: &Repository,
        legacy: &Path,
        out: &mut PeerChannelOutcome,
    ) {
        if !self.applied(sender.id, recipient.id) || !crate::sync::ANNOUNCE_LEGACY_DUAL_WRITE {
            return;
        }
        let Some(view) = self.source(recipient.id) else {
            return;
        };
        let Ok(root) = repo_root(recipient) else {
            return;
        };
        let guard = specs_policy_guard(recipient.id);
        let Ok(_hold) = guard.try_lock() else { return };
        if view.recheck(db, git, recipient, &root).is_err() || !view.writable(git, &root) {
            return;
        }
        let Ok(dir) = legacy.strip_prefix(&root) else {
            return;
        };
        let dir = dir.to_string_lossy().replace('\\', "/");
        if !dir.split('/').all(component)
            || edit_clocks::check_clock_parents(&root, &format!("{dir}/probe")).is_err()
        {
            return;
        }
        let prefix = format!("docs/InOutBox/inbox/{}/", sender.canonical_folder_name());
        let inbox = root.join(&prefix);
        let pinned = |rel: &str| -> Result<bool, String> {
            let mut args = vec!["log", "-1", "--format=%H"];
            args.extend(view.tips.values().map(String::as_str));
            args.extend(["--", rel]);
            Ok(!git_sync::run_ok(git, &root, &args)?.stdout.is_empty())
        };
        for name in crate::sync::announce_bodies(&inbox) {
            let path = format!("{prefix}{name}");
            let dest = format!("{dir}/{name}");
            if !component(&name)
                || view.held.contains(&path)
                || view.deleted.contains(&path)
                || legacy.join(&name).exists()
                || !matches!(pinned(&dest), Ok(false))
            {
                continue;
            }
            let Ok(Some(bytes)) =
                edit_clocks::read_worktree_file(&root, &path, Some(edit_clocks::MAX_BYTES))
            else {
                continue;
            };
            let observed = view.files.get(&path) == Some(&bytes)
                || db
                    .peer_delivery_sha(sender.id, recipient.id, &name)
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some(&edit_clocks::value_hash(&bytes));
            if !observed {
                continue;
            }
            let write = || -> std::io::Result<()> {
                std::fs::create_dir_all(legacy)?;
                let mut tmp = tempfile::NamedTempFile::new_in(legacy)?;
                tmp.write_all(&bytes)?;
                tmp.persist_noclobber(legacy.join(&name))?;
                Ok(())
            };
            match write() {
                Ok(()) => out.copied += 1,
                Err(e) => out
                    .errors
                    .push(SyncIssue::new(Code::MigrationFailed, name).detail(e)),
            }
        }
        // Legacy files never bootstrap a shared body. Retire only the
        // byte-identical projection of an observed, completed delivery.
        for name in crate::sync::announce_bodies(legacy) {
            if !component(&name) || inbox.join(&name).exists() {
                continue;
            }
            let path = format!("{prefix}{name}");
            let removed = self.writes.get(&recipient.id).and_then(|w| w.get(&path)) == Some(&None);
            if !view.deleted.contains(&path) && !removed {
                continue;
            }
            let dest = format!("{dir}/{name}");
            let Ok(Some(bytes)) =
                edit_clocks::read_worktree_file(&root, &dest, Some(edit_clocks::MAX_BYTES))
            else {
                continue;
            };
            let Ok(Some(claim)) = db.peer_delivery_sha(sender.id, recipient.id, &name) else {
                continue;
            };
            if claim == edit_clocks::value_hash(&bytes)
                && closure::staged(git, &root, &[dest]).is_ok_and(|s| s.is_empty())
                && std::fs::remove_file(legacy.join(name)).is_ok()
            {
                out.pruned += 1
            }
        }
    }

    /// `true` means this pair belongs to the published transport, including
    /// when verification failed. Never fall back to a stale local mirror.
    pub(in crate::sync) fn apply(
        &mut self,
        db: &AppDb,
        a: &Repository,
        b: &Repository,
        legacy: &[(&Path, &Path)],
        out: &mut PeerChannelOutcome,
    ) -> bool {
        let key = (a.id.min(b.id), a.id.max(b.id));
        if self.unavailable(a.id) || self.unavailable(b.id) || self.applied.contains(&key) {
            return true;
        }
        let sa = self.source(a.id);
        let sb = self.source(b.id);
        if sa.is_none() && sb.is_none() && !shared(db, a) && !shared(db, b) {
            return false;
        }
        if sa.is_some() != shared(db, a) || sb.is_some() != shared(db, b) {
            return true;
        }
        let Some(project) = self.project else {
            return true;
        };
        let Some(git) = crate::git_ops::cached_git() else {
            return true;
        };
        let check = || -> Result<(), String> {
            let current = routes(db, project)?;
            for (repo, other, s) in [(a, b, sa), (b, a, sb)] {
                let root = Path::new(repo.local_path.as_deref().ok_or("unbound endpoint")?);
                let live = db.get_repository(repo.id).map_err(|e| e.to_string())?;
                let peers = current.get(&repo.id).ok_or("route removed")?;
                let name = other.canonical_folder_name();
                if !root.is_dir()
                    || live.local_path != repo.local_path
                    || live.github_name != repo.github_name
                    || live.project_id != repo.project_id
                    || live.role != repo.role
                    || peers.get(&other.id) != Some(&name)
                    || peers
                        .values()
                        .filter(|n| n.eq_ignore_ascii_case(&name))
                        .count()
                        != 1
                    || !component(&name)
                    || shared(db, repo) != s.is_some()
                {
                    return Err("ambiguous or stale InOutBox binding".into());
                }
                if let Some(s) = s {
                    if !s.allows_peer(&name) {
                        return Err("ambiguous InOutBox peer address".into());
                    }
                    s.recheck(db, &git, repo, root)?;
                } else if !inoutbox::allows_address(db, repo, &name) {
                    return Err("ambiguous local InOutBox peer address".into());
                }
                for dir in ["inbox", "outbox", "pact"] {
                    edit_clocks::check_clock_parents(
                        &root,
                        &format!("docs/InOutBox/{dir}/{name}/probe"),
                    )?;
                }
            }
            Ok(())
        };
        if let Err(e) = check() {
            eprintln!("[inoutbox] pair {}:{}: {e}", a.id, b.id);
            return true;
        }
        // Closure owns its own ordered locks, and rechecks the route.
        let mut ab = closure::before_mirror_with_snapshot(Some(db), a, b, legacy, out, sa, sb);
        let mut ba = closure::before_mirror_with_snapshot(Some(db), b, a, &[], out, sb, sa);
        let locks = [key.0, key.1].map(specs_policy_guard);
        let holds = locks.each_ref().map(|lock| lock.try_lock().ok());
        if holds.iter().any(Option::is_none) {
            let held = [key.0, key.1].into_iter().zip(&holds);
            self.busy
                .extend(held.filter(|(_, hold)| hold.is_none()).map(|(id, _)| id));
            return true;
        }
        if let Err(e) = check() {
            eprintln!("[inoutbox] pair {}:{}: {e}", a.id, b.id);
            return true;
        }
        let (left, right) = published_peers::reconcile(db, a, b, sa, sb, out);
        ab.extend(left);
        ba.extend(right);
        let remote = remote_req::assigned(db, a, b) || remote_req::assigned(db, b, a);
        delivery::mirror(db, &git, a, b, sa, sb, &ab, remote, out);
        delivery::mirror(db, &git, b, a, sb, sa, &ba, remote, out);
        for (id, path, hash) in out.writes.drain(..) {
            self.writes.entry(id).or_default().insert(path, hash);
        }
        self.applied.insert(key);
        true
    }
}

fn component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains(['/', '\\', ':', '?', '*', '[', ']'])
        && !s.chars().any(char::is_control)
}

pub(super) fn channel_artifact(name: &str) -> bool {
    name.split('/').all(|part| {
        let part = part.to_ascii_lowercase();
        !matches!(
            part.as_str(),
            "archive" | "registry.md" | ".git" | ".gitignore" | ".gitattributes" | ".env"
        ) && !part.ends_with(".approved")
            && !part.ends_with(".conflict")
    })
}

fn authored(lane: &str, name: &str, login: &str) -> bool {
    if !channel_artifact(name) || !name.split('/').all(component) {
        return false;
    }
    match lane {
        "pact" => name.starts_with("PACT-") && name.ends_with(".md") && !name.contains('/'),
        "inbox" => {
            name.strip_suffix(".response.md")
                .is_some_and(|stem| ReqName::parse(&format!("{stem}.md")).is_some())
                || name.split_once(".ack/").is_some_and(|(body, key)| {
                    body.starts_with("ANNOUNCE-")
                        && body.ends_with(".md")
                        && !body.contains('/')
                        && ss::logins_equal(key, login)
                })
        }
        "outbox" => {
            !name.ends_with(".response.md")
                && !name.split('/').any(|p| p.ends_with(".ack"))
                && ReqName::from_marker(name).is_none()
        }
        _ => false,
    }
}

/// Only send a writer branch already based on its published tip. Other
/// histories must go through the regular merge and publication machinery.
fn publish_paths(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
    peers: &BTreeMap<i64, String>,
    source: &Snapshot,
    replicas: Option<&Writes>,
    explicit: bool,
    attempted: &mut BTreeSet<String>,
) -> Result<Option<Snapshot>, String> {
    let branch = source
        .writer_branch()
        .ok_or("missing writer branch")?
        .clone();
    let current = current_branch(git, root)?.as_ref() == Some(&branch);
    let Some(base) = source.tips.get(&branch) else {
        return Ok(None);
    };
    let login = db.github_login().ok_or("missing login")?;
    let account = remote_req::rule_proposal_account(db);
    if git_sync::is_protected_branch(&branch) || !repo_ready(git, root) {
        return Ok(None);
    }
    let Some(head) = git_sync::rev_parse(git, root, &local_ref(&branch))? else {
        return Ok(None);
    };
    if !current && &head == base {
        return Ok(None);
    }
    if replicas.is_some() && !current {
        return Ok(None);
    }
    let dirty = if current {
        shared_dirty_paths(git, root, &["docs/InOutBox".into()])?
    } else {
        vec![]
    };
    let mut remote = BTreeSet::new();
    let mut pending_pacts = BTreeSet::new();
    for (id, label) in peers {
        let other = db.get_repository(*id).map_err(|e| e.to_string())?;
        if replicas.is_none() {
            pending_pacts.extend(published_peers::pending_pacts(db, repo, &other)?);
        }
        if remote_req::assigned(db, repo, &other) || remote_req::assigned(db, &other, repo) {
            remote.insert(label.as_str());
        }
    }
    let allowed = |path: &str| {
        let Some(rest) = path.strip_prefix("docs/InOutBox/") else {
            return false;
        };
        let mut split = rest.splitn(3, '/');
        let (Some(kind), Some(peer), Some(name)) = (split.next(), split.next(), split.next())
        else {
            return false;
        };
        if !matches!(kind, "outbox" | "inbox" | "pact")
            || !channel_artifact(name)
            || !name.split('/').all(component)
            || !component(peer)
            || !source.allows_peer(peer)
            || peers
                .values()
                .filter(|p| p.eq_ignore_ascii_case(peer))
                .count()
                != 1
            || !peers.values().any(|p| p == peer)
            || (remote.contains(peer) && remote_req_artifact(name))
        {
            return false;
        }
        if let Some(writes) = replicas {
            return writes.contains_key(path);
        }
        !pending_pacts.contains(path)
            && authored(kind, name, &login)
            && (!source.held.contains(path) || kind == "inbox")
    };
    let changes: Vec<_> = dirty
        .into_iter()
        .map(|(p, _)| p)
        .filter(|p| {
            allowed(p)
                && (!closure::is_req_marker(p) || replicas.is_some_and(|w| w.get(p) == Some(&None)))
        })
        .collect();
    attempted.extend(changes.iter().cloned());
    if changes.is_empty() && &head == base {
        return Ok(None);
    }
    if !git_sync::is_ancestor(git, root, base, &head)? {
        return Ok(None);
    }
    let published = if current {
        maintenance::require_published_at(db, git, repo, root, &head)?
    } else {
        // Never read the unrelated checkout to prepare this branch.
        maintenance::require_published_refs(db, git, repo, root)?.0
    };
    let writer = if ss::logins_equal(&login, &published.structure.main.login) {
        Some(&published.structure.main.dev_branch)
    } else {
        published
            .structure
            .participants
            .iter()
            .find(|p| ss::logins_equal(&p.login, &login))
            .map(|p| &p.branch)
    };
    if writer != Some(&branch) {
        return Ok(None);
    }
    let mut scope = changes;
    if base != &head {
        let bytes = git_bytes(
            git,
            root,
            &[
                "log",
                "-m",
                "--format=",
                "--name-only",
                "--no-renames",
                "-z",
                &format!("{base}..{head}"),
            ],
            &[],
        )?;
        let paths = std::str::from_utf8(&bytes)
            .map_err(|e| e.to_string())?
            .split('\0')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        scope.extend(paths.iter().filter(|p| allowed(p)).map(|p| p.to_string()));
        attempted.extend(scope.iter().cloned());
        if !commits_are_ours(git, root, &head, Some(base), false, false)?
            || paths.iter().any(|p| {
                !allowed(p)
                    && !scope
                        .iter()
                        .any(|s| edit_clocks::ledger_locations(s).any(|l| l == *p))
            })
        {
            return Ok(None);
        }
    }
    scope.sort();
    scope.dedup();
    if scope.is_empty() {
        return Ok(None);
    }
    let mut exact = scope.clone();
    exact.extend(scope.iter().flat_map(|p| edit_clocks::ledger_locations(p)));
    let tip = if !current {
        head.clone()
    } else {
        for path in &scope {
            edit_clocks::check_clock_parents(root, path)?;
            if let Some(writes) = replicas {
                let bytes =
                    edit_clocks::read_worktree_file(root, path, Some(edit_clocks::MAX_BYTES))?;
                if writes.get(path) != Some(&bytes.as_deref().map(edit_clocks::value_hash)) {
                    return Ok(None);
                }
            }
        }
        if !closure::staged(git, root, &exact)?.is_empty() {
            return Ok(None);
        }
        source.recheck(db, git, repo, root)?;
        let mut diagnostics = Vec::new();
        let fences = closure::deletion_fences(db, repo)?;
        let held = stamp_worktree_with_layout(
            git,
            root,
            &scope,
            true,
            Some(&published.marker),
            published.origin.held.clone(),
            &fences,
            &mut diagnostics,
        )?;
        if exact.iter().any(|p| held.contains(p)) {
            return Ok(None);
        }
        let paths: Vec<_> = active_paths(git, root, &exact)?
            .iter()
            .map(PathBuf::from)
            .collect();
        let (subject, body) = commit_message(&login);
        if matches!(
            commit_paths(
                git,
                root,
                &branch,
                &paths,
                &subject,
                Some(&body),
                SDH_COMMIT_NAME,
                SDH_COMMIT_EMAIL
            )?,
            CommitOutcome::WrongBranch { .. }
        ) {
            return Ok(None);
        }
        git_sync::rev_parse(git, root, "HEAD")?.ok_or("writer branch missing")?
    };
    if &tip == base {
        return Ok(None);
    }
    // Revalidate the final immutable tip (including hooks and a concurrent
    // checkout change); a path-filtered log alone skips merge-only edits.
    if !safe_range(git, root, base, &tip, &exact, &login)? {
        return Ok(None);
    }
    verify_recovered_input_with_proofs(
        git,
        root,
        &tip,
        &published.marker,
        scope,
        &published.structure,
        &published.origin,
        &published.heads,
    )?;
    source.recheck(db, git, repo, root)?;
    if !net_slot(
        NetKind::Push,
        repo.id,
        root,
        if explicit {
            Duration::ZERO
        } else {
            min_net_interval()
        },
    ) {
        return Ok(None);
    }
    // Both writers need the account fence at the actual process spawn.
    let pushed = push_owner_tips(db, git, root, &[(&tip, &branch, Some(base))], &account);
    // A transport error can mean the reply was lost after the ref moved.
    git_sync::fetch_shared_heads(git, root).map_err(|e| e.to_string())?;
    let next = snapshot(db, git, repo, root)?;
    if next.tips.get(&branch) != Some(&tip) {
        maintenance::check_push_results(1, &pushed.map_err(|e| e.to_string())?)?;
        return Err("publication not confirmed".into());
    }
    if next
        .tips
        .iter()
        .any(|(name, sha)| name != &branch && source.tips.get(name) != Some(sha))
    {
        return Err("concurrent InOutBox publication".into());
    }
    Ok(Some(next))
}

fn safe_range(
    git: &GitBinary,
    root: &Path,
    base: &str,
    tip: &str,
    exact: &[String],
    login: &str,
) -> Result<bool, String> {
    if !git_sync::is_ancestor(git, root, base, tip)?
        || !commits_are_ours(git, root, tip, Some(base), false, false)?
    {
        return Ok(false);
    }
    let range = format!("{base}..{tip}");
    let messages = git_bytes(git, root, &["log", "-z", "--format=%b", &range], &[])?;
    for message in std::str::from_utf8(&messages)
        .map_err(|e| e.to_string())?
        .split_terminator('\0')
    {
        let mut authors = message
            .lines()
            .filter_map(|line| line.strip_prefix("SDH-Participant:"));
        if !authors
            .next()
            .is_some_and(|a| ss::logins_equal(a.trim(), login))
            || authors.next().is_some()
        {
            return Ok(false);
        }
    }
    let bytes = git_bytes(
        git,
        root,
        &[
            "log",
            "-m",
            "--format=",
            "--name-only",
            "--no-renames",
            "-z",
            &range,
        ],
        &[],
    )?;
    let names = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
    Ok(names
        .split('\0')
        .filter(|s| !s.is_empty())
        .all(|s| exact.iter().any(|p| p == s)))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{configure, g, gb, write};
    use super::*;

    #[test]
    fn neighbor_becoming_busy_between_phases_is_not_settled() {
        let db = AppDb::new(":memory:".into()).unwrap();
        let project = db.create_project("consumer", None, "standard").unwrap();
        let other = db.create_project("service", None, "microservice").unwrap();
        let root = tempfile::tempdir().unwrap();
        let repo = db
            .insert_local_repository(
                root.path().to_str().unwrap(),
                "service",
                Some(other.id),
                Some("server"),
            )
            .unwrap();
        let id = db.bump_repo_id(repo.id);
        let mut pass = new_pass(&db.get_repository(id).unwrap(), root.path(), "owner");
        pass.issue(SyncIssue::new(Code::SharedFetchFailed, "obsolete pass"));
        let mut sync = SharedSync::empty();
        sync.requested_project = Some(project.id);
        sync.passes.push(pass);
        let guard = specs_policy_guard(id);
        let busy = guard.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let job = std::thread::spawn(move || {
            tx.send(sync.finish(&db, None).busy).unwrap();
        });
        let completed = rx.recv_timeout(Duration::from_secs(3));
        drop(busy);
        job.join().unwrap();
        let skipped = completed.expect("publication must not wait on the neighbour");
        assert_eq!(skipped, BTreeSet::from([id]));
    }

    #[test]
    fn a_busy_repo_is_named_by_phase_a_and_the_exchange() {
        let db = AppDb::new(":memory:".into()).unwrap();
        db.set_setting("github_login", "owner").unwrap();
        let project = db.create_project("app", None, "standard").unwrap().id;
        let tmp = tempfile::tempdir().unwrap();
        let add = |name: &str| {
            let root = tmp.path().join(name);
            std::fs::create_dir_all(root.join(".git")).unwrap();
            let repo = db
                .upsert_repository(&format!("owner/{name}"), None, None, None, None, None)
                .unwrap();
            let id = db.bump_repo_id(repo.id);
            db.set_repo_local_path(id, root.to_str()).unwrap();
            db.assign_repository(id, Some(project), Some("server"))
                .unwrap();
            id
        };
        let (id, other) = (add("api"), add("mate"));
        db.set_shared_mode(id, true).unwrap();
        db.add_peer_link(id, other).unwrap();
        let guards = [id, other].map(specs_policy_guard);
        let holds = guards.each_ref().map(|g| g.lock().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        let job = std::thread::spawn(move || {
            let phase_a =
                run_phase_a_observed(&db, Some(&gb()), Some(project), None, true, &|_| {});
            let mut prepared = Exchange::default();
            prepared.prepare(&db, &gb(), project, &mut SharedSync::empty(), true);
            let mut published = Exchange {
                neighbors: vec![db.get_repository(id).unwrap()],
                writes: BTreeMap::from([(id, Writes::new())]),
                ..Default::default()
            };
            published.publish_neighbors(&db, &gb());
            tx.send((phase_a.busy, prepared.busy, published.busy))
                .unwrap();
        });
        let skipped = rx.recv_timeout(Duration::from_secs(30));
        drop(holds);
        job.join().unwrap();
        let (phase_a, prepared, published) = skipped.expect("a skip must not wait");
        assert_eq!(phase_a, BTreeSet::from([id, other]));
        assert_eq!(prepared, BTreeSet::from([id]));
        assert_eq!(published, BTreeSet::from([id]));
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn a_pair_with_a_busy_side_names_only_that_side() {
        let fx = inoutbox::tests::activated();
        let db = &fx.main_db;
        let host = db.get_repository(fx.main_repo).unwrap();
        let mate = db.create_project("Mate", None, "standard").unwrap().id;
        let root = fx._tmp.path().join("mate");
        std::fs::create_dir(&root).unwrap();
        let mate = db
            .insert_local_repository(root.to_str().unwrap(), "mate", Some(mate), Some("server"))
            .unwrap();
        let mate = db.get_repository(db.bump_repo_id(mate.id)).unwrap();
        db.add_peer_link(host.id, mate.id).unwrap();
        let view = snapshot(db, &gb(), &host, &fx.main_dir).unwrap();
        let mut exchange = Exchange {
            project: Some(fx.project_id),
            sources: BTreeMap::from([(host.id, view)]),
            ..Default::default()
        };
        // The holder lets go by itself, so a wrong wait fails, not hangs.
        let (held, taken) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let id = mate.id;
        let holder = std::thread::spawn(move || {
            let guard = specs_policy_guard(id);
            let _hold = guard.lock().unwrap();
            held.send(()).unwrap();
            let _ = released.recv_timeout(Duration::from_secs(60));
        });
        taken.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut out = PeerChannelOutcome::default();
        assert!(exchange.apply(db, &host, &mate, &[], &mut out));
        assert_eq!(exchange.busy, BTreeSet::from([mate.id]));
        assert!(!exchange.applied(host.id, mate.id));
        release.send(()).unwrap();
        holder.join().unwrap();
        assert!(exchange.apply(db, &host, &mate, &[], &mut out));
        assert!(exchange.applied(host.id, mate.id));
    }

    #[test]
    fn preliminary_publication_respects_lane_authorship() {
        for name in [
            "registry.md",
            "archive/REQ-1.md",
            "note.md.approved",
            "file.conflict",
            "ANNOUNCE-1.md.ack/owner",
            "REQ-1.response.md",
            "REQ-1.impl.md",
        ] {
            assert!(!authored("outbox", name, "owner"), "{name}");
        }
        assert!(authored("outbox", "attachments/new/file.txt", "owner"));
        assert!(authored("inbox", "REQ-1.response.md", "owner"));
        assert!(authored("inbox", "ANNOUNCE-1.md.ack/Owner", "owner"));
        assert!(!authored("inbox", "ANNOUNCE-1.md.ack/helper", "owner"));
        assert!(!authored("inbox", "REQ-1.md", "owner"));
        assert!(!authored("pact", "unrelated.md", "owner"));
        assert!(authored("pact", "PACT-1.ack.md", "owner"));
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn narrow_push_rejects_changes_introduced_only_in_a_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = "docs/InOutBox/outbox/service/REQ-300_demo.md";
        g(root, &["init", "-qb", "dev"]);
        configure(root);
        g(root, &["commit", "--allow-empty", "-qm", "base"]);
        let base = g(root, &["rev-parse", "HEAD"]);
        g(root, &["branch", "peer"]);
        write(root, path, "question\n");
        g(root, &["add", path]);
        let author = format!("{SDH_COMMIT_NAME} <{SDH_COMMIT_EMAIL}>");
        let commit = || {
            g(
                root,
                &[
                    "commit",
                    "-qm",
                    "chore(sdh-sync): sync shared files",
                    "-m",
                    "SDH-Participant: owner",
                    "--author",
                    &author,
                ],
            );
            g(root, &["rev-parse", "HEAD"])
        };
        let clean = commit();
        let scope = vec![path.to_owned()];
        assert!(safe_range(&gb(), root, &base, &clean, &scope, "owner").unwrap());
        assert!(!safe_range(&gb(), root, &base, &clean, &scope, "helper").unwrap());
        g(root, &["switch", "-q", "peer"]);
        g(root, &["commit", "--allow-empty", "-qm", "parallel"]);
        g(root, &["switch", "-q", "dev"]);
        g(root, &["merge", "--no-commit", "peer"]);
        write(root, "src.rs", "private\n");
        g(root, &["add", "src.rs"]);
        let merge = commit();
        assert!(!safe_range(&gb(), root, &base, &merge, &scope, "owner").unwrap());
        assert_eq!(g(root, &["show", "HEAD:src.rs"]), "private");
    }
}
