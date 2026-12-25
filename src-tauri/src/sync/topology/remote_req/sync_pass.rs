use super::*;
use crate::{
    git_sync,
    models::{SyncIssue, SyncIssueCode},
    sync::{
        self,
        topology::exchange::{
            self, Action, Audience, CloseIntent, Disclosure, ExchangeStorage, Session,
        },
    },
};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[path = "source_ignore.rs"]
mod source_ignore;
use crate::sync::shared::req_lanes::Snapshot;
use source_ignore::SourceLane;

const MAX_MARKDOWN: u64 = 256 * 1024;

#[cfg(test)]
mod ignore_regression {
    use super::*;

    #[test]
    fn remote_lane_never_enters_a_normal_git_add_all() {
        let git = GitBinary::new(PathBuf::from("git"));
        let temp = tempfile::tempdir().unwrap();
        let bare = temp.path().join("bare");
        let checkout = temp.path().join("checkout");
        let g = |cwd: &Path, args: &[&str]| {
            let result = git_sync::run_ok(&git, cwd, args).unwrap();
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        g(
            temp.path(),
            &["init", "--bare", "-b", "dev", bare.to_str().unwrap()],
        );
        g(
            temp.path(),
            &["clone", bare.to_str().unwrap(), checkout.to_str().unwrap()],
        );
        g(
            &checkout,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "source",
            ],
        );
        g(&checkout, &["push", "origin", "HEAD:refs/heads/dev"]);
        let head = g(&checkout, &["rev-parse", "HEAD"]);
        let origin_head = g(&bare, &["rev-parse", "refs/heads/dev"]);
        g(
            &checkout,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/owner/writer.git",
            ],
        );
        let path = checkout.join("docs/remote-req/outbox").join("a".repeat(64));
        let exclude = checkout.join(".git/info/exclude");
        fs::write(&exclude, b"# preserve this\r\n/dev-only").unwrap();
        prepare_source_lane(&git, &checkout, "owner/writer", &path).unwrap();
        let rules = fs::read(&exclude).unwrap();
        assert!(rules.starts_with(b"# preserve this\r\n/dev-only\n"));
        prepare_source_lane(&git, &checkout, "owner/writer", &path).unwrap();
        assert_eq!(fs::read(&exclude).unwrap(), rules);
        for name in [
            "REQ-001.md",
            "REQ-001.response.md",
            "REQ-001.impl.md",
            ".sdh-pending.tmp",
        ] {
            fs::write(path.join(name), "private").unwrap();
        }
        fs::write(checkout.join("intentional.txt"), "normal source edit").unwrap();
        g(&checkout, &["add", "-A"]);
        assert_eq!(
            g(&checkout, &["diff", "--cached", "--name-only"]),
            "intentional.txt"
        );
        assert_eq!(g(&checkout, &["rev-parse", "HEAD"]), head);
        assert_eq!(g(&bare, &["rev-parse", "refs/heads/dev"]), origin_head);

        let marker = path.join("REQ-001.impl.md");
        let marker_rel = format!("docs/remote-req/outbox/{}/REQ-001.impl.md", "a".repeat(64));
        g(&checkout, &["add", "-f", "--", &marker_rel]);
        let source = SourceLane::bind(&git, &checkout, "owner/writer", &path).unwrap();
        assert!(source
            .with_clean_index::<()>(|| panic!("staged marker must block the file effect"))
            .is_err());
        assert_eq!(fs::read_to_string(&marker).unwrap(), "private");
        g(
            &checkout,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "forced marker fixture",
            ],
        );
        assert!(source.check().unwrap_err().contains("tracked or staged"));
        g(&checkout, &["rm", "--cached", "--", &marker_rel]);
        assert!(source.check().unwrap_err().contains("tracked or staged"));
    }

    #[test]
    fn linked_worktree_uses_common_exclude_and_its_own_index() {
        let git = GitBinary::new(PathBuf::from("git"));
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let linked = temp.path().join("linked");
        let g = |cwd: &Path, args: &[&str]| git_sync::run_ok(&git, cwd, args).unwrap();
        g(temp.path(), &["init", "-b", "dev", main.to_str().unwrap()]);
        g(
            &main,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "source",
            ],
        );
        g(
            &main,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/owner/writer.git",
            ],
        );
        g(
            &main,
            &["worktree", "add", "-b", "other", linked.to_str().unwrap()],
        );
        let relative = format!("docs/remote-req/inbox/{}", "b".repeat(64));
        let dir = linked.join(&relative);
        let exclude = main.join(".git/info/exclude");
        let before = fs::read(&exclude).unwrap();
        let _ = prepare_source_lane(&git, &linked, "other/writer", &dir).unwrap_err();
        let fake = temp.path().join("not-a-worktree");
        fs::create_dir(&fake).unwrap();
        fs::write(
            fake.join(".git"),
            format!("gitdir: {}\n", main.join(".git").display()),
        )
        .unwrap();
        assert!(prepare_source_lane(&git, &fake, "owner/writer", &fake.join(&relative)).is_err());
        assert_eq!(fs::read(&exclude).unwrap(), before);
        let source = source_lane(&git, &linked, "owner/writer", &dir).unwrap();
        assert!(fs::read_to_string(&exclude)
            .unwrap()
            .lines()
            .any(|line| line == format!("/{relative}/")));
        let marker = dir.join("REQ-001.impl.md");
        source
            .with_clean_index(|| fs::write(&marker, "private marker").map_err(io_error))
            .unwrap();
        g(&linked, &["add", "-A"]);
        assert!(g(&linked, &["ls-files"]).stdout.is_empty());
        assert!(g(&main, &["ls-files"]).stdout.is_empty());

        let lock = g(
            &linked,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "index.lock",
            ],
        );
        let lock = PathBuf::from(String::from_utf8(lock.stdout).unwrap().trim());
        fs::write(&lock, b"other Git process").unwrap();
        assert!(source
            .with_clean_index::<()>(|| panic!("must not mutate with a held index lock"))
            .is_err());
        assert_eq!(fs::read(&lock).unwrap(), b"other Git process");
        fs::remove_file(&lock).unwrap();
        fs::write(linked.join(".gitignore"), format!("!/{relative}/\n")).unwrap();
        assert!(source.check().unwrap_err().contains("override"));
    }
}

#[derive(Serialize)]
pub(crate) struct RouteStatus {
    pub id: String,
    pub server: String,
    pub microservice: String,
    pub writer: String,
    pub status: String,
    pub revoked: bool,
    pub participant: bool,
    pub outbox: String,
    pub inbox: String,
    pub requests: Vec<RequestStatus>,
}

#[derive(Serialize)]
pub(crate) struct RequestStatus {
    pub filename: String,
    pub sender: String,
    pub recipient: String,
    pub revision: Option<Revision>,
    pub closing: bool,
    pub responded: bool,
    pub public_candidate: Option<Revision>,
    pub public_path: Option<String>,
    pub public_review: Option<PublicReview>,
}

fn lane(row: &Installed, repo: &Repository, reverse: bool) -> Result<PathBuf, String> {
    let root = Path::new(
        repo.local_path
            .as_deref()
            .ok_or("remote REQ writer has no local checkout")?,
    );
    Ok(root.join(row.local_lane(reverse)?))
}

/// Bound preparation for ordinary sync and registration. The ignore becomes
/// effective before the app exposes a directory in which to queue work.
pub(super) fn prepare_source_lane(
    git: &GitBinary,
    root: &Path,
    slug: &str,
    dir: &Path,
) -> Result<(), String> {
    source_lane(git, root, slug, dir).map(|_| ())
}

fn source_lane<'a>(
    git: &'a GitBinary,
    root: &'a Path,
    slug: &str,
    dir: &Path,
) -> Result<SourceLane<'a>, String> {
    let source = SourceLane::bind(git, root, slug, dir)?;
    source.install(|| safe_dirs(root, dir, true).map(|_| ()))?;
    Ok(source)
}

fn artifact(dir: &Path, name: &ReqName, kind: Artifact) -> PathBuf {
    dir.join(match kind {
        Artifact::Body => name.as_str().into(),
        Artifact::Response => name.response_name(),
        Artifact::Marker => format!("{}.impl.md", name.as_str().strip_suffix(".md").unwrap()),
    })
}

pub(super) fn safe_dirs(root: &Path, dir: &Path, create: bool) -> Result<bool, String> {
    let relative = dir
        .strip_prefix(root)
        .map_err(|_| "invalid remote REQ lane path")?;
    let mut current = root.to_path_buf();
    for part in relative.components() {
        let std::path::Component::Normal(part) = part else {
            return Err("invalid remote REQ lane path".into());
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(md)
                if md.is_dir()
                    && !md.file_type().is_symlink()
                    && fs::canonicalize(&current)
                        .ok()
                        .and_then(|p| p.parent().map(Path::to_path_buf))
                        == current.parent().and_then(|p| fs::canonicalize(p).ok()) => {}
            Ok(_) => return Err("remote REQ lane crosses a link or non-directory".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(false);
                }
                fs::create_dir(&current).map_err(io_error)?;
            }
            Err(e) => return Err(io_error(e)),
        }
        match fs::symlink_metadata(current.join(".git")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(e)),
            Ok(_) => return Err("remote REQ lane crosses a nested Git checkout".into()),
        }
    }
    Ok(true)
}

pub(super) fn read(root: &Path, path: &Path) -> Result<Option<String>, String> {
    if !safe_dirs(
        root,
        path.parent().ok_or("invalid remote REQ artifact path")?,
        false,
    )? {
        return Ok(None);
    }
    match fs::symlink_metadata(path) {
        Ok(md) if md.is_file() && !md.file_type().is_symlink() && md.len() <= MAX_MARKDOWN => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(e)),
        Ok(_) => return Err("remote REQ artifact is not a bounded regular file".into()),
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(io_error)?
        .take(MAX_MARKDOWN + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > MAX_MARKDOWN || bytes.contains(&0) {
        return Err("remote REQ artifact is oversized or contains NUL".into());
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| "remote REQ Markdown is not UTF-8".into())
}

fn io_error(e: std::io::Error) -> String {
    e.to_string()
}
fn revision(text: Option<&str>) -> Option<Revision> {
    text.map(|s| Revision::of(s.as_bytes()))
}

pub(super) fn list_names(root: &Path, lane: &Path) -> Result<BTreeSet<ReqName>, String> {
    if !safe_dirs(root, lane, false)? {
        return Ok(BTreeSet::new());
    }
    fs::read_dir(lane)
        .map_err(io_error)?
        .try_fold(BTreeSet::new(), |mut names, entry| {
            if let Some(name) = entry
                .map_err(io_error)?
                .file_name()
                .to_str()
                .and_then(|n| ReqName::new(n).ok())
            {
                names.insert(name);
            }
            Ok(names)
        })
}

fn owner_binding_current(db: &AppDb, r: &Installed) -> Result<(), String> {
    if !r.parent {
        return Ok(());
    }
    if db
        .topology_owner_binding(r.project_id)
        .map_err(db_error)?
        .as_ref()
        != Some(&r.link.anchor)
    {
        return Err("canonical owner binding changed".into());
    }
    let connected = db
        .list_project_microservices(r.project_id)
        .map_err(db_error)?
        .into_iter()
        .any(|id| {
            db.server_repo_of_microservice(id).is_ok_and(|repo| {
                repo.github_name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(&r.link.microservice))
                    && repo
                        .github_id
                        .is_none_or(|id| Some(id) == r.link.microservice_id)
            })
        });
    if connected {
        Ok(())
    } else {
        Err("local owner disconnected the exact REQ peer".into())
    }
}

pub(crate) fn run_project(db: &AppDb, git: &GitBinary, project_id: i64) -> Vec<String> {
    let _guard = SYNC_PASS.lock().unwrap();
    let auth = match credentials(&db.conn.lock().unwrap()) {
        Ok(auth) => auth,
        Err(e) => return vec![e],
    };
    let rows = match rows(db) {
        Ok(rows) => rows,
        Err(e) => return vec![e],
    };
    // T-000327: an outdated Git delivers nothing through shared branches, but
    // must not strand a withdrawal of consent.
    let delivers = git.too_old_for_shared().is_none();
    let mut issues = Vec::new();
    if delivers {
        issues = shared_lane::participant_pass(db, git, project_id, &auth);
    }
    for mut row in rows
        .into_iter()
        .filter(|r| r.installed.project_id == project_id)
        .filter(|r| delivers || r.installed.revoked)
    {
        let mut ticket = None;
        let status = match run_route(db, git, &mut row, &auth, &mut ticket) {
            Ok(status) => status,
            Err(error) => {
                issues.push(format!(
                    "{} → {}: {error}",
                    row.installed.local(),
                    row.installed.peer()
                ));
                error
            }
        };
        row.installed.status = status;
        if let Err(e) = save_authorized(db, &mut row, &auth, ticket.as_ref(), None) {
            issues.push(e);
        }
    }
    issues
}

/// One reported error of `run_project` as a sync issue. A transfer that
/// GitHub refused to the SDH token is marked like the shared ones: the user
/// can act on it. Everything else stays a diagnostic.
pub(crate) fn issue(error: String) -> SyncIssue {
    let refused = if error.starts_with("Auth: ") {
        Some(0)
    } else {
        error.find(": Auth: ").map(|i| i + 2)
    };
    let Some(at) = refused else {
        return SyncIssue::new(SyncIssueCode::PeerChannelFailed, "Remote REQ").detail(error);
    };
    let (before, detail) = error.split_at(at);
    // Exchange and anchor errors name `owner/repo/ref`; any other concerns
    // the local writer that every line of the pass starts with.
    let last = before.rsplit("; ").next().unwrap_or_default();
    let named = |mark| {
        let (_, target) = last.rsplit_once(mark)?;
        let mut parts = target.splitn(3, '/');
        Some(format!("{}/{}", parts.next()?, parts.next()?))
    };
    let write = named("REQ write ");
    let repo = write
        .clone()
        .or_else(|| named("REQ read "))
        .or_else(|| named(super::super::ANCHOR_FETCH_FAILED))
        .unwrap_or_else(|| before.split([' ', ':']).next().unwrap_or_default().into());
    let code = if write.is_some() || detail.starts_with("Auth: git push ") {
        SyncIssueCode::SharedPushFailed
    } else {
        SyncIssueCode::SharedFetchFailed
    };
    SyncIssue::new(code, repo).detail(detail)
}

fn run_route(
    db: &AppDb,
    git: &GitBinary,
    row: &mut Row,
    auth: &Credentials,
    used_ticket: &mut Option<Ticket>,
) -> Result<String, String> {
    let route = row.installed.clone();
    if route.revoked
        && route.revocation_source_done == [true, true]
        && route.revocation_exchange_done == [true, true]
    {
        return Ok("revoked".into());
    }
    let (ticket, facts) = current_facts(db, row)?;
    if ticket.credentials != *auth {
        return Err("remote REQ credential generation changed; retry".into());
    }
    *used_ticket = Some(ticket.clone());
    let policy = sync::shared::specs_policy_guard(route.local_id);
    let _policy = policy.lock().unwrap();
    if route.revoked {
        // Withdrawal of consent is not delivery and must not depend on what
        // delivery required: the peer endpoint, the audience map or the
        // canonical edge may already be gone. Fresh authentication and
        // verified administration of exactly the same writer authorize only
        // the withdrawal/deactivation of this approval's own consent. The
        // checkout state is deliberately not verified: a detached HEAD or a
        // share being disabled must not strand active consent.
        let (repo, writer) =
            registration::revocation_writer(db, git, &route, &facts, ticket.issued)?;
        let git = &git_sync::github::for_repo(git, db, &repo, &ticket.credentials.login);
        let mut problems = Vec::new();
        let root = Path::new(repo.local_path.as_deref().unwrap());
        let ticket_deadline = ticket.issued + FRESH;
        let exchange_pending = route
            .revocation_exchange_done
            .into_iter()
            .filter(|done| !done)
            .count();
        let key = route.key()?;
        with_route(db, row, &ticket, root, || Ok(()))?;
        let (order, exchange_reserve) = revocation_schedule(
            &mut db.remote_req.2.lock().unwrap(),
            &key,
            exchange_pending,
        );
        let source_deadline = ticket_deadline - exchange_reserve;
        // Observe the owner ref only while source work can use it, and
        // share one observation across both directions. Fence public source
        // controls before the first exchange operation.
        if route.revocation_source_done.contains(&false) && Instant::now() < source_deadline {
            let mut owner = crate::sync::shared::req_lanes::OwnerRef::fetch(
                db,
                git,
                &repo,
                root,
                source_deadline,
            );
            for public in [true, false] {
                for reverse in order {
                    let i = usize::from(reverse);
                    if row.installed.revocation_source_done[i]
                        || shared_lane::Scope::new(&route, reverse).is_public() != public
                        || Instant::now() >= source_deadline
                    {
                        continue;
                    }
                    let result = revoke_source_control(
                        db,
                        row,
                        &route,
                        &repo,
                        reverse,
                        &ticket,
                        source_deadline,
                        &mut owner,
                    );
                    if let Err(e) = result.and_then(|()| {
                        row.installed.revocation_source_done[i] = true;
                        save_authorized(db, row, &ticket.credentials, Some(&ticket), Some(root))
                    }) {
                        let pair = route.link.route(reverse);
                        problems.push(format!("{} → {}: {e}", pair.sender, pair.recipient));
                    }
                }
            }
        }
        for_each_pending_exchange(
            order,
            row.installed.revocation_exchange_done,
            ticket_deadline,
            Instant::now,
            |reverse, deadline| {
                let result = withdraw_exchange_lane(
                    db, git, row, &route, &writer, reverse, &ticket, root, deadline,
                );
                if let Err(e) = result.and_then(|()| {
                    row.installed.revocation_exchange_done[usize::from(reverse)] = true;
                    save_authorized(db, row, &ticket.credentials, Some(&ticket), Some(root))
                }) {
                    let pair = route.link.route(reverse);
                    problems.push(format!("{} → {}: {e}", pair.sender, pair.recipient));
                }
            },
        );
        if row.installed.revocation_source_done == [true, true]
            && row.installed.revocation_exchange_done == [true, true]
        {
            db.remote_req.2.lock().unwrap().remove(&key);
        }
        if !problems.is_empty() {
            return Err(problems.join("; "));
        }
        return Ok(revocation_status(
            &row.installed.revocation_source_done,
            &row.installed.revocation_exchange_done,
        )
        .into());
    }
    let (account, _, _) =
        registration::check_facts(&route.link, route.local(), &route.login, &facts)?;
    if account != route.account_id {
        return Err("authenticated GitHub account changed".into());
    }
    if registration::audiences(&facts) != route.audiences {
        return Err(
            "a GitHub repository audience changed; previous remote REQ consent is not valid".into(),
        );
    }
    let evidence = registration::endpoint_facts(&route.link, &facts, ticket.issued)?;
    let (repo, writer) = registration::registration_ok(
        db,
        git,
        route.project_id,
        route.local_id,
        route.local(),
        &route.login,
        Some(&evidence),
    )?;
    let git = &git_sync::github::for_repo(git, db, &repo, &ticket.credentials.login);
    sync::shared::verify_req_sender_checkout(
        git,
        Path::new(repo.local_path.as_deref().unwrap()),
        &repo,
    )?;
    owner_binding_current(db, &route)?;
    let anchor = registration::canonical(db, git, &route.link)?;
    let mut awaiting = false;
    let mut problems = Vec::new();
    for reverse in [false, true] {
        match run_direction(
            db, git, row, &route, &repo, &writer, &evidence, &anchor, reverse, &ticket,
        ) {
            Ok(needs_ack) => awaiting |= needs_ack,
            Err(e) => {
                let pair = route.link.route(reverse);
                let prefixed = format!("{} → {}: {e}", pair.sender, pair.recipient);
                if row.installed.revoked {
                    // The direction just disarmed this route: the pass must
                    // not run the other direction with the cloned,
                    // still-active approvals and grants — it could deliver
                    // after revocation has already been persisted.
                    return Err(prefixed);
                }
                problems.push(prefixed);
            }
        }
    }
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    Ok(if awaiting {
        "awaiting peer acknowledgement"
    } else {
        "ready"
    }
    .into())
}

/// Leave one full snapshot-and-push opportunity for exchange cleanup,
/// plus a dispatch window for the second exchange direction if pending.
const EXCHANGE_RESERVE: Duration = Duration::from_secs(45);
const NEXT_DIRECTION_RESERVE: Duration = Duration::from_secs(15);

/// Alternate which component gets the larger time reserve. Over four
/// passes each direction leads once with each reserve, so a slow source
/// and both exchange directions each get a full attempt even when the
/// other components keep timing out. Source controls still run first.
fn revocation_schedule(
    next_pass: &mut BTreeMap<String, u8>,
    key: &str,
    exchange_pending: usize,
) -> ([bool; 2], Duration) {
    let pass = next_pass.entry(key.to_owned()).or_default();
    let reverse_first = matches!(*pass, 1 | 2);
    let exchange_reserve = match (exchange_pending, *pass) {
        (0, _) => Duration::ZERO,
        (1, 0 | 2) => EXCHANGE_RESERVE,
        (2, 0 | 2) => EXCHANGE_RESERVE + NEXT_DIRECTION_RESERVE,
        (pending, _) => NEXT_DIRECTION_RESERVE * pending as u32,
    };
    *pass = (*pass + 1) % 4;
    ([reverse_first, !reverse_first], exchange_reserve)
}

fn for_each_pending_exchange(
    order: [bool; 2],
    done: [bool; 2],
    deadline: Instant,
    now: impl Fn() -> Instant,
    mut withdraw: impl FnMut(bool, Instant),
) {
    for (position, reverse) in order.into_iter().enumerate() {
        let another_pending = position == 0 && !done[usize::from(!reverse)];
        let direction_deadline = if another_pending {
            deadline - NEXT_DIRECTION_RESERVE
        } else {
            deadline
        };
        if !done[usize::from(reverse)] && now() < direction_deadline {
            withdraw(reverse, direction_deadline);
        }
    }
}

/// The operator-facing status of a revoked route. "revoked" is a
/// completion claim: it is correct exactly when every withdrawal
/// component — both source directions and both exchange lanes — has been
/// confirmed. Anything less is pending work and must display as such,
/// because the string is persisted and shown in Connections while probe
/// scheduling and the renewal gate independently use the flags: a route
/// may legitimately show progress and refuse renewal at once, but it must
/// never display a completion it has not reached.
fn revocation_status(source_done: &[bool; 2], exchange_done: &[bool; 2]) -> &'static str {
    if source_done.iter().all(|d| *d) && exchange_done.iter().all(|d| *d) {
        "revoked"
    } else {
        "revoking"
    }
}

/// Source withdrawal through the light owner authority: the DB-pinned
/// trusted owner ref and the exact descriptor binding, with no chronology,
/// branch, HEAD or participant document history in the way. `OwnerRef`
/// yields no ref exactly when no control could ever have been published,
/// which satisfies withdrawal; otherwise completion requires the checked
/// inversion push (or a verified absent/inactive descriptor).
fn revoke_source_control(
    db: &AppDb,
    row: &mut Row,
    route: &Installed,
    repo: &Repository,
    reverse: bool,
    ticket: &Ticket,
    deadline: Instant,
    owner: &mut Result<Option<crate::sync::shared::req_lanes::OwnerRef<'_>>, String>,
) -> Result<(), String> {
    let root = Path::new(repo.local_path.as_deref().unwrap());
    let scope = shared_lane::Scope::new(route, reverse);
    let owner = match owner {
        // No enrollment evidence of any kind: nothing was ever published.
        Ok(None) => return Ok(()),
        Ok(Some(owner)) => owner,
        Err(e) => return Err(e.clone()),
    };
    let mut spawn = |cmd: &mut std::process::Command| {
        with_route(db, row, ticket, root, || {
            if Instant::now() >= deadline {
                return Err("remote REQ source withdrawal deadline elapsed; retry".into());
            }
            cmd.spawn().map_err(io_error)
        })
    };
    shared_lane::deactivate(&scope, route.withdrawn_generation, owner, repo, &mut spawn)
}

/// Withdrawal of exactly this approval's own consent on the writer's own
/// exchange ref. The session never fetches the peer; its checkpoint is
/// carried forward. A writer with no lane of its own never published
/// consent there, which satisfies the withdrawal.
fn withdraw_exchange_lane(
    db: &AppDb,
    git: &GitBinary,
    row: &mut Row,
    route: &Installed,
    writer: &exchange::LocalWriter,
    reverse: bool,
    ticket: &Ticket,
    root: &Path,
    deadline: Instant,
) -> Result<(), String> {
    let i = usize::from(reverse);
    let storage = ExchangeStorage::for_revocation(
        git,
        writer,
        &route.approvals[i],
        exchange::visibility_attestation(&route.audiences),
        deadline,
    )
        .map_err(exchange_error)?;
    #[cfg(test)]
    let storage = super::super::TEST_ORIGINS
        .with(|origins| {
            let origins = origins.borrow();
            let ordered = route.link.route(reverse);
            (
                origins.get(&ordered.sender).cloned(),
                origins.get(&ordered.recipient).cloned(),
            )
        })
        .pipe(|pair| match pair {
            (Some(a), Some(b)) => storage.fixture_urls(Path::new(&a), Path::new(&b)),
            _ => storage,
        });
    let session = storage.snapshot().map_err(exchange_error)?;
    let checked = session
        .checkpoint_refs(&db.remote_req.1, &row.installed.refs[i])
        .map_err(exchange_error)?;
    row.installed.refs[i] = checked;
    save_authorized(db, row, &ticket.credentials, Some(ticket), Some(root))?;
    if !session.has_own_lane() {
        // A lane that never existed is not created for its own withdrawal:
        // the cleartext binding in it — anchor, endpoints, writer
        // identities — could be the first disclosure of the topology to a
        // wider audience than the revoked approval ever authorized. The
        // blind retirement still stops a still-active copy of the approval
        // from creating the first lane later, and commits to nothing but
        // the consent it retires.
        publish_checked(db, row, ticket, root, None, Some(deadline), |spawn| {
            session.publish_blind_retirement(spawn)
        })?;
        return Ok(());
    }
    publish_checked(db, row, ticket, root, None, Some(deadline), |spawn| {
        session.publish_at_spawn(
            if route.side(reverse) == Side::Recipient {
                Action::RevokeAcknowledgement
            } else {
                Action::WithdrawOffer
            },
            spawn,
        )
    })?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_direction(
    db: &AppDb,
    git: &GitBinary,
    row: &mut Row,
    route: &Installed,
    repo: &Repository,
    writer: &exchange::LocalWriter,
    evidence: &exchange::EndpointEvidence,
    anchor: &super::super::VerifiedAnchor,
    reverse: bool,
    ticket: &Ticket,
) -> Result<bool, String> {
    let root = Path::new(repo.local_path.as_deref().unwrap());
    let dir = lane(route, repo, reverse)?;
    with_route(db, row, ticket, root, || Ok(()))?;
    let shared = if shared_lane::installed(db, route)? {
        Some(Snapshot::fetch(
            db,
            git,
            repo,
            root,
            &ticket.credentials.login,
        )?)
    } else {
        None
    };
    // Active routes only: revocation is handled by run_direction_revoked.
    let local = if shared.is_some() {
        None
    } else {
        Some(source_lane(git, root, route.local(), &dir)?)
    };
    let scope = shared_lane::Scope::new(route, reverse);
    let i = usize::from(reverse);
    let discovery = exchange::Discovery::from_anchor(anchor.clone(), &route.link.route(reverse))
        .map_err(exchange_error)?;
    let storage = ExchangeStorage::new(
        git,
        &discovery,
        writer,
        evidence,
        &route.approvals[i],
        exchange::visibility_attestation(&route.audiences),
    )
        .map_err(exchange_error)?;
    #[cfg(test)]
    let storage = super::super::TEST_ORIGINS
        .with(|origins| {
            let origins = origins.borrow();
            let ordered = route.link.route(reverse);
            (
                origins.get(&ordered.sender).cloned(),
                origins.get(&ordered.recipient).cloned(),
            )
        })
        .pipe(|pair| match pair {
            (Some(a), Some(b)) => storage.fixture_urls(Path::new(&a), Path::new(&b)),
            _ => storage,
        });
    let side = route.side(reverse);
    let mut session = storage.snapshot().map_err(exchange_error)?;
    let checked = session
        .checkpoint_refs(&db.remote_req.1, &row.installed.refs[i])
        .map_err(exchange_error)?;
    row.installed.refs[i] = checked;
    save_authorized(db, row, &ticket.credentials, Some(ticket), Some(root))?;
    // Retirement of exactly this approval's consent on this writer's own
    // lane is authoritative evidence that consent was revoked. An ordinary
    // active pass never re-arms it: the route disarms locally and waits
    // for an explicit re-approval. A consent freshly allocated by the
    // approval ceremony is simply not retired, so a renewal re-offers
    // without any crossing permission — the wire itself refuses to
    // re-publish a retired grant, whoever tries and whenever the
    // retirement landed.
    if session.own_consent_retired() {
        row.installed.disarm();
        save_authorized(db, row, &ticket.credentials, Some(ticket), Some(root))?;
        return Err("remote REQ consent was withdrawn outside this installation; renewal requires an explicit re-approval".into());
    }
    let probe_name = ReqName::new("REQ-status.md").map_err(exchange_error)?;
    if !session
        .progress(&probe_name)
        .map_err(exchange_error)?
        .acknowledged
    {
        if side == Side::Recipient && !session.has_peer_offer() {
            return Ok(true);
        }
        let handshake = if side == Side::Sender {
            Action::Offer
        } else {
            Action::Acknowledge
        };
        match publish_checked(db, row, ticket, root, None, None, |spawn| {
            session.publish_at_spawn(handshake, spawn)
        })? {
            exchange::Outcome::AlreadyCurrent => {
                return Ok(true);
            }
            exchange::Outcome::Published => {}
        }
        session = storage.snapshot().map_err(exchange_error)?;
        let checked = session
            .checkpoint_refs(&db.remote_req.1, &row.installed.refs[i])
            .map_err(exchange_error)?;
        row.installed.refs[i] = checked;
        save_authorized(db, row, &ticket.credentials, Some(ticket), Some(root))?;
    }
    // No file operations if the exchange has not authorized this lane.
    if !session
        .progress(&probe_name)
        .map_err(exchange_error)?
        .acknowledged
    {
        return Ok(true);
    }
    let mut spawn = |cmd: &mut std::process::Command| {
        with_route(db, row, ticket, root, || cmd.spawn().map_err(io_error))
    };
    let scope = if let Some(snap) = &shared {
        session.ensure_remote_tips().map_err(exchange_error)?;
        let Some(installed) = shared_lane::setup(&scope, snap, repo, &mut spawn)? else {
            return Ok(false);
        };
        installed
    } else {
        scope
    };
    let worktree = scope.worktree_fence(db, repo.id, root, |key, value| {
        with_authority(
            db,
            &ticket.credentials,
            Some((&route.key()?, ticket)),
            true,
            |conn, _| {
                row.verify_checkout(conn, root)?;
                shared_lane::save_worktree_fence(conn, key, value)
            },
        )
    })?;
    let source = if let Some(snap) = &shared {
        let public = scope.is_public().then_some(shared_lane::PublicAuthor {
            db,
            auth: &ticket.credentials,
            repo_id: repo.id,
            account_id: route.account_id,
        });
        if shared_lane::sync_scope(
            &scope,
            snap,
            &worktree,
            public.as_ref(),
            &mut spawn,
            |next, path, bytes| {
                with_route(db, row, ticket, root, || {
                    snap.adopt_draft(next, path, bytes)
                })
            },
        )? {
            return Ok(false);
        }
        LaneSource::Shared(snap)
    } else {
        let source = local
            .as_ref()
            .ok_or("remote REQ worktree was not prepared")?;
        source.check()?;
        LaneSource::Local(source)
    };
    let mut names = source.names(root, &dir)?;
    names.extend(session.requests());
    names.extend(row.installed.documents[i].keys().cloned());
    if !names.is_empty() {
        session.ensure_remote_tips().map_err(exchange_error)?;
        with_route(db, row, ticket, root, || Ok(()))?;
    }
    // At most one checked publish per lane per ordinary pass. Inbound
    // checkpoints for other files are revisited on the next pass.
    let mut blocked_public = false;
    for name in names {
        let body_binding = route.approvals[i].binding();
        let mut doc = row.installed.documents[i]
            .get(&name)
            .cloned()
            .unwrap_or_else(|| Document::new(body_binding, &name));
        let generation = doc.checkpoint.generation();
        let progress = session
            .settle(&mut doc.checkpoint, generation)
            .map_err(exchange_error)?;
        save_doc(db, row, ticket, root, i, &name, &doc)?;
        let mut data = LaneDoc {
            db,
            source: &source,
            row,
            i,
            root,
            dir: &dir,
            name: &name,
            binding: body_binding,
            doc,
            ticket,
            worktree: &worktree,
            consent: if shared.is_some() || !scope.is_public() {
                scope.generation()
            } else {
                None
            },
        };
        let work = match data.reconcile(side, progress) {
            Err(e) if e == SHARED_ADVANCED => return Ok(false),
            other => other?,
        };
        if let Some(action) = work {
            // Shared public authored data reached this point only through
            // reconcile's checked, current-generation author-event proof.
            let source_consent = (shared.is_some() && scope.is_public())
                .then(|| action.markdown_revision())
                .flatten();
            let public = source_consent
                .as_ref()
                .or_else(|| route.public_documents[i].get(&name));
            if route.approvals[i].audience() == exchange::Audience::ApprovedPublic
                && !action.allows_public(public)
            {
                blocked_public = true;
                continue;
            }
            if let LaneSource::Shared(snap) = &source {
                snap.verify_pins()?;
            }
            publish_checked(db, row, ticket, root, Some(&source), None, |spawn| {
                action.publish(session, public, spawn)
            })?;
            break;
        }
    }
    if blocked_public {
        Err("queued Markdown requires explicit approval of the exact public revision".into())
    } else {
        Ok(false)
    }
}

const SHARED_ADVANCED: &str = "remote REQ shared replica advanced";

enum LaneSource<'a> {
    Local(&'a SourceLane<'a>),
    Shared(&'a Snapshot<'a>),
}

impl<'a> LaneSource<'a> {
    fn local(&self) -> Option<&SourceLane<'a>> {
        match self {
            Self::Local(source) => Some(source),
            Self::Shared(_) => None,
        }
    }

    fn relative(&self, root: &Path, path: &Path) -> Result<String, String> {
        let _ = self;
        path.strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .map(|p| p.replace('\\', "/"))
            .ok_or("invalid shared remote REQ path".into())
    }

    fn read(&self, root: &Path, path: &Path) -> Result<Option<String>, String> {
        match self {
            Self::Local(_) => read(root, path),
            Self::Shared(snap) => {
                let rel = self.relative(root, path)?;
                snap.unstaged(&rel)?;
                snap.pair(snap.owner_tip(), &rel, MAX_MARKDOWN)?
                    .text
                    .map(|b| {
                        String::from_utf8(b)
                            .map_err(|_| "remote REQ Git blob is not Markdown UTF-8".into())
                    })
                    .transpose()
            }
        }
    }

    fn names(&self, root: &Path, dir: &Path) -> Result<BTreeSet<ReqName>, String> {
        match self {
            Self::Local(_) => list_names(root, dir),
            Self::Shared(snap) => {
                let dir = self.relative(root, dir)?;
                Ok(snap
                    .paths(snap.owner_tip(), &dir)?
                    .into_iter()
                    .filter_map(|path| {
                        let filename = path.strip_prefix(&format!("{dir}/"))?;
                        ReqName::new(filename).ok()
                    })
                    .collect())
            }
        }
    }
}

fn exchange_error(e: exchange::Error) -> String {
    e.to_string()
}

fn publish_checked(
    db: &AppDb,
    row: &Row,
    ticket: &Ticket,
    root: &Path,
    source: Option<&LaneSource<'_>>,
    deadline: Option<Instant>,
    publish: impl FnOnce(&mut git_sync::PushSpawn<'_>) -> Result<exchange::Outcome, exchange::Error>,
) -> Result<exchange::Outcome, String> {
    let mut spawned = 0;
    let outcome = publish(&mut |cmd| {
        #[cfg(test)]
        rendezvous(db, Boundary::Push);
        let mut spawn = || {
            with_route(db, row, ticket, root, || {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Err("remote REQ exchange withdrawal deadline elapsed; retry".into());
                }
                cmd.spawn().map_err(io_error)
            })
        };
        let child = match source {
            Some(LaneSource::Local(source)) => source.with_clean_index(spawn),
            Some(LaneSource::Shared(snap)) => {
                snap.check_local_pins()?;
                spawn()
            }
            None => spawn(),
        }?;
        spawned += 1;
        Ok(child)
    })
    .map_err(|e| {
        if spawned > 0 {
            format!("REQ push already dispatched; refetch before retry: {e}")
        } else {
            exchange_error(e)
        }
    })?;
    #[cfg(test)]
    if spawned > 0 {
        rendezvous(db, Boundary::AfterPush);
    }
    with_route(db, row, ticket, root, || Ok(())).map_err(|e| match outcome {
        exchange::Outcome::Published => format!(
            "push already dispatched; refetch to reconcile without applying a stale receipt: {e}"
        ),
        exchange::Outcome::AlreadyCurrent => e,
    })?;
    Ok(outcome)
}

#[cfg(test)]
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub(super) enum Boundary {
    Push,
    AfterPush,
    File,
}

#[cfg(test)]
type Rendezvous = (Boundary, Box<dyn FnOnce(&AppDb)>);

#[cfg(test)]
thread_local! {
    static BEFORE_EFFECT: std::cell::RefCell<Option<Rendezvous>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn before_effect(boundary: Boundary, action: impl FnOnce(&AppDb) + 'static) {
    BEFORE_EFFECT.with(|hook| {
        assert!(hook
            .borrow_mut()
            .replace((boundary, Box::new(action)))
            .is_none())
    });
}

#[cfg(test)]
fn rendezvous(db: &AppDb, boundary: Boundary) {
    let hook = BEFORE_EFFECT.with(|hook| {
        let mut hook = hook.borrow_mut();
        if hook
            .as_ref()
            .is_some_and(|(expected, _)| *expected == boundary)
        {
            hook.take()
        } else {
            None
        }
    });
    if let Some((_, run)) = hook {
        run(db);
    }
}

// Scoped helper for the test-only alternate address mapping (no production URL input).
#[cfg(test)]
trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
#[cfg(test)]
impl<T> Pipe for T {}

fn save_doc(
    db: &AppDb,
    row: &mut Row,
    ticket: &Ticket,
    root: &Path,
    i: usize,
    name: &ReqName,
    doc: &Document,
) -> Result<(), String> {
    row.installed.documents[i].insert(name.clone(), doc.clone());
    save_authorized(db, row, &ticket.credentials, Some(ticket), Some(root))
}

enum Work {
    Send {
        name: ReqName,
        expected: Option<Revision>,
        text: String,
    },
    Respond {
        request: RequestRevision,
        expected: Option<Revision>,
        text: String,
    },
    Close(RequestRevision, CloseVia),
    Absent(exchange::Closure),
}

impl Work {
    fn markdown_revision(&self) -> Option<Revision> {
        match self {
            Self::Send { text, .. } | Self::Respond { text, .. } => {
                Some(Revision::of(text.as_bytes()))
            }
            _ => None,
        }
    }

    fn allows_public(&self, public: Option<&Revision>) -> bool {
        self.markdown_revision()
            .is_none_or(|hash| public == Some(&hash))
    }

    fn publish(
        self,
        session: Session<'_, '_>,
        public: Option<&Revision>,
        spawn: &mut git_sync::PushSpawn<'_>,
    ) -> Result<exchange::Outcome, exchange::Error> {
        let disclosure = |text: &str| {
            if public == Some(&Revision::of(text.as_bytes())) {
                Disclosure::ExplicitlyPublic
            } else {
                Disclosure::Private
            }
        };
        match &self {
            // No default text disclosure on a public ref. The explicit
            // registration applies to route metadata, never to file contents.
            Self::Send {
                name,
                expected,
                text,
            } => session.publish_at_spawn(
                Action::Send {
                    name,
                    expected_active: expected.as_ref(),
                    markdown: text,
                    disclosure: disclosure(text),
                },
                spawn,
            ),
            Self::Respond {
                request,
                expected,
                text,
            } => session.publish_at_spawn(
                Action::Respond {
                    request,
                    expected_response: expected.as_ref(),
                    markdown: text,
                    disclosure: disclosure(text),
                },
                spawn,
            ),
            Self::Close(request, via) => {
                let intent: CloseIntent = session.close_intent(request, *via)?;
                session.publish_at_spawn(Action::Close(&intent), spawn)
            }
            Self::Absent(closure) => {
                session.publish_at_spawn(Action::RecordAbsence(closure), spawn)
            }
        }
    }
}

struct LaneDoc<'a> {
    db: &'a AppDb,
    source: &'a LaneSource<'a>,
    row: &'a mut Row,
    i: usize,
    root: &'a Path,
    dir: &'a Path,
    name: &'a ReqName,
    binding: &'a Binding,
    doc: Document,
    ticket: &'a Ticket,
    worktree: &'a shared_lane::WorktreeFence,
    consent: Option<Uuid>,
}

impl LaneDoc<'_> {
    fn save(&mut self) -> Result<(), String> {
        save_doc(
            self.db,
            self.row,
            self.ticket,
            self.root,
            self.i,
            self.name,
            &self.doc,
        )
    }

    fn file(&self, kind: Artifact) -> PathBuf {
        artifact(self.dir, self.name, kind)
    }

    fn read(&self, kind: Artifact) -> Result<Option<String>, String> {
        self.source.read(self.root, &self.file(kind))
    }

    fn authored(&self, kind: Artifact, text: &str) -> Result<bool, String> {
        let path = self.source.relative(self.root, &self.file(kind))?;
        match self.source {
            LaneSource::Local(_) => Ok(self.worktree.allows(&path, text.as_bytes())),
            LaneSource::Shared(snap) => {
                let against = (matches!(kind, Artifact::Response)
                    || (matches!(kind, Artifact::Marker)
                        && self.row.installed.approvals[self.i].audience()
                            == Audience::ApprovedPublic))
                    .then(|| self.source.relative(self.root, &self.file(Artifact::Body)))
                    .transpose()?;
                if self.consent.is_none() && against.is_none() {
                    return Ok(true);
                }
                snap.authored_in(&path, MAX_MARKDOWN, self.consent, against.as_deref())
            }
        }
    }

    /// Returns false on contested bytes. A plan saved before the disk
    /// mutation recovers a crash between that mutation and its ledger update.
    fn adopt(
        &mut self,
        kind: Artifact,
        proved: Option<Revision>,
        text: Option<&str>,
        body: Option<Revision>,
    ) -> Result<bool, String> {
        let path = self.file(kind);
        let before = revision(self.source.read(self.root, &path)?.as_deref());
        let after = revision(text);
        if before == after {
            return Ok(before == proved || after.is_none());
        }
        if before != proved {
            return Ok(false);
        }
        if self.doc.pending.is_some() {
            return Err("another remote REQ worktree change must be reconciled first".into());
        }
        self.doc.pending = Some(LocalChange {
            artifact: kind,
            before: proved,
            after,
            body,
        });
        self.save()?;
        // Git/index verification can block. Fence again after it at the
        // actual file effect, using the already-durable restart plan.
        if let LaneSource::Shared(snap) = self.source {
            let rel = self.source.relative(self.root, &path)?;
            let prior = snap.pair(snap.owner_tip(), &rel, MAX_MARKDOWN)?;
            let mut changes = Vec::new();
            snap.changes(
                &rel,
                &prior,
                Some(text.map(|s| s.as_bytes().to_vec())),
                &mut changes,
            )?;
            if snap
                .publish(&changes, vec![rel], None, &mut |cmd| {
                    #[cfg(test)]
                    rendezvous(self.db, Boundary::File);
                    with_route(self.db, self.row, self.ticket, self.root, || {
                        cmd.spawn().map_err(io_error)
                    })
                })?
                .is_some()
            {
                return Err(SHARED_ADVANCED.into());
            }
            return Ok(false);
        }
        self.source
            .local()
            .ok_or("remote REQ worktree not prepared")?
            .with_clean_index(|| {
                #[cfg(test)]
                rendezvous(self.db, Boundary::File);
                with_route(self.db, self.row, self.ticket, self.root, || {
                    if revision(read(self.root, &path)?.as_deref()) != before {
                        return Ok(false);
                    }
                    if let Some(text) = text {
                        safe_dirs(self.root, self.dir, true)?;
                        let mut file =
                            tempfile::NamedTempFile::new_in(self.dir).map_err(io_error)?;
                        file.write_all(text.as_bytes())
                            .and_then(|_| file.as_file().sync_all())
                            .map_err(io_error)?;
                        if before.is_none() {
                            file.persist_noclobber(&path)
                                .map_err(|e| io_error(e.error))?;
                        } else if revision(read(self.root, &path)?.as_deref()) == before {
                            file.persist(&path).map_err(|e| io_error(e.error))?;
                        } else {
                            return Ok(false);
                        }
                    } else {
                        fs::remove_file(&path).map_err(io_error)?;
                    }
                    Ok(true)
                })
            })
    }

    fn complete(&mut self) -> Result<(), String> {
        self.doc.pending = None;
        self.save()
    }

    fn reconcile(
        &mut self,
        side: Side,
        progress: exchange::Progress,
    ) -> Result<Option<Work>, String> {
        if let Some(pending) = self.doc.pending.clone() {
            if revision(self.read(pending.artifact)?.as_deref()) == pending.after {
                match pending.artifact {
                    Artifact::Body if side == Side::Recipient => self.doc.body = pending.after,
                    Artifact::Response => {
                        let replica = pending
                            .body
                            .zip(pending.after)
                            .map(|(body, text)| Replica { body, text });
                        if side == Side::Sender {
                            self.doc.response = replica;
                        } else {
                            self.doc.reply = replica;
                        }
                    }
                    _ => {}
                }
            }
            // No bridge write on restart: if the disk is unchanged or
            // independently edited, re-evaluate the new snapshot first.
            self.complete()?;
        }
        let body_text = self.read(Artifact::Body)?;
        let body = revision(body_text.as_deref());
        if side == Side::Sender {
            if let Some(close) = self.doc.close.clone() {
                if progress
                    .closed
                    .iter()
                    .any(|c| c.closure.request() == &close.request)
                {
                    // Exact closed body and recorded replica/intent only.
                    if self
                        .doc
                        .response
                        .as_ref()
                        .is_some_and(|r| r.body == close.request.body)
                    {
                        let hash = self.doc.response.as_ref().map(|r| r.text.clone());
                        if self.adopt(Artifact::Response, hash, None, None)? {
                            self.doc.response = None;
                            self.complete()?;
                        }
                    }
                    if let Some(marker) = close.marker.clone() {
                        if self.adopt(Artifact::Marker, Some(marker), None, None)? {
                            self.complete()?;
                        }
                    }
                    if self.adopt(Artifact::Body, Some(close.request.body.clone()), None, None)? {
                        self.complete()?;
                    }
                    if revision(self.read(Artifact::Body)?.as_deref()).as_ref()
                        == Some(&close.request.body)
                    {
                        return Err(
                            "closed remote REQ body remains staged or busy; cleanup will retry"
                                .into(),
                        );
                    }
                    self.doc.close = None;
                    if self.doc.observed.as_ref() == Some(&close.request.body) {
                        self.doc.observed = None;
                    }
                    self.save()?;
                } else if self.consent.is_some_and(|consent| consent != close.consent) {
                    // A revoked generation's unpublished close intent is
                    // not permission to dispatch under the new consent.
                    self.doc.close = None;
                    self.save()?;
                } else if body.as_ref() == Some(&close.request.body)
                    && progress
                        .open
                        .as_ref()
                        .is_some_and(|open| open.request == close.request)
                {
                    return Ok(Some(Work::Close(close.request, close.via)));
                } else if body.as_ref() != Some(&close.request.body) {
                    // A newer file edit invalidates a pending intent but not
                    // a closure already proved above.
                    self.doc.close = None;
                    self.save()?;
                }
            }
            if let Some(text) = body_text {
                let request = RequestRevision::new(self.binding, self.name, text.as_bytes());
                if progress
                    .closed
                    .iter()
                    .any(|c| c.closure.allows_prune(&request))
                {
                    return Ok(None); // reappearing bytes are never reopened
                }
                if let Some(open) = progress
                    .open
                    .as_ref()
                    .filter(|open| open.request == request)
                {
                    self.doc.observed = Some(request.body.clone());
                    if let Some(response) = &open.response {
                        let prior = self.doc.response.as_ref().map(|r| r.text.clone());
                        if self.adopt(
                            Artifact::Response,
                            prior,
                            Some(&response.markdown),
                            Some(request.body.clone()),
                        )? {
                            self.doc.response = Some(Replica {
                                body: request.body.clone(),
                                text: response.revision.clone(),
                            });
                            self.complete()?;
                        }
                    } else if let Some(prior) = self
                        .doc
                        .response
                        .as_ref()
                        .filter(|prior| prior.body != request.body)
                    {
                        if self.adopt(Artifact::Response, Some(prior.text.clone()), None, None)? {
                            self.doc.response = None;
                            self.complete()?;
                        }
                    }
                    if self.doc.close.is_none() {
                        let prove = || {
                            let Some(text) = self.read(Artifact::Marker)? else {
                                return Ok(None);
                            };
                            if !self.authored(Artifact::Marker, &text)? {
                                return Ok(None);
                            }
                            Ok(marker_revision(Some(text), &request.body))
                        };
                        let marker = match self.source.local() {
                            Some(local) => local.with_clean_index(prove)?,
                            None => prove()?,
                        };
                        if let Some(marker) = marker {
                            self.doc.close = Some(QueuedClose {
                                consent: self.row.installed.consent_generation,
                                request: request.clone(),
                                via: CloseVia::SenderImplementation,
                                marker: Some(marker),
                            });
                            self.save()?;
                            return Ok(Some(Work::Close(request, CloseVia::SenderImplementation)));
                        }
                    }
                    self.save()?;
                } else if self.authored(Artifact::Body, &text)? {
                    if progress
                        .retired
                        .iter()
                        .any(|r| *r == Revision::of(text.as_bytes()))
                    {
                        // The wire never re-activates retired exact bytes:
                        // scheduling them again would only starve every
                        // later filename behind an AlreadyCurrent break.
                        return Ok(None);
                    }
                    return Ok(Some(Work::Send {
                        name: self.name.clone(),
                        expected: progress.open.map(|p| p.request.body),
                        text,
                    }));
                }
            }
        } else {
            for closed in progress.closed {
                let target = &closed.closure.request().body;
                if self.doc.body.as_ref() == Some(target)
                    && self.adopt(Artifact::Body, Some(target.clone()), None, None)?
                {
                    self.doc.body = None;
                    self.complete()?;
                }
                if self.doc.reply.as_ref().is_some_and(|r| &r.body == target) {
                    let hash = self.doc.reply.as_ref().map(|r| r.text.clone());
                    if self.adopt(Artifact::Response, hash, None, None)? {
                        self.doc.reply = None;
                        self.complete()?;
                    }
                }
                if !closed.recipient_absent
                    && revision(self.read(Artifact::Body)?.as_deref()).as_ref() != Some(target)
                    && !self.doc.reply.as_ref().is_some_and(|r| &r.body == target)
                {
                    if self.doc.observed.as_ref() == Some(target) {
                        self.doc.observed = None;
                        self.save()?;
                    }
                    return Ok(Some(Work::Absent(closed.closure)));
                }
            }
            if let Some(open) = progress.open {
                let current = &open.request.body;
                let response = self.read(Artifact::Response)?;
                let observed = self.doc.observed.as_ref() == Some(current);
                let prior = self.doc.body.clone();
                let installed =
                    self.adopt(Artifact::Body, prior.clone(), Some(&open.markdown), None)?;
                if installed {
                    self.doc.body = Some(current.clone());
                    // Keep the old reply's binding if the body just changed;
                    // it may not be republished under the replacement.
                    if !observed {
                        self.doc.quarantined_reply = revision(response.as_deref());
                    }
                    self.doc.observed = Some(current.clone());
                    self.complete()?;
                }
                if installed && observed {
                    if let Some(text) = response {
                        let hash = Revision::of(text.as_bytes());
                        if !self.authored(Artifact::Response, &text)? {
                            return Ok(None);
                        }
                        let stale = self
                            .doc
                            .reply
                            .as_ref()
                            .is_some_and(|r| r.body != *current && r.text == hash);
                        if !stale && self.doc.quarantined_reply.as_ref() != Some(&hash) {
                            self.doc.quarantined_reply = None;
                            self.doc.reply = Some(Replica {
                                body: current.clone(),
                                text: hash.clone(),
                            });
                            self.save()?;
                            if !open.response.as_ref().is_some_and(|r| r.revision == hash) {
                                return Ok(Some(Work::Respond {
                                    request: open.request,
                                    text,
                                    expected: open
                                        .response
                                        .map(|r| r.revision)
                                        .or(open.stale_response),
                                }));
                            }
                        }
                    }
                }
            }
        }
        Ok(None)
    }
}

fn marker_revision(bytes: Option<String>, body_hash: &Revision) -> Option<Revision> {
    let bytes = bytes?;
    let binding = marker_line(body_hash.clone());
    (bytes.lines().next() == Some(binding.as_str())).then(|| Revision::of(bytes.as_bytes()))
}

pub(super) fn marker_line(body: Revision) -> String {
    format!("SDH-REQ-Body-SHA256: {}", String::from(body))
}

pub(crate) fn confirm(
    db: &AppDb,
    git: &GitBinary,
    project_id: i64,
    id: &str,
    filename: &str,
    expected: Revision,
) -> Result<(), String> {
    let mut row = find(db, project_id, id)?;
    let route = row.installed.clone();
    if route.revoked {
        return Err("remote REQ route is revoked".into());
    }
    let policy = sync::shared::specs_policy_guard(route.local_id);
    let _policy = policy.lock().unwrap();
    let (ticket, facts) = current_facts(db, &row)?;
    let (id, _, _) = registration::check_facts(&route.link, route.local(), &route.login, &facts)?;
    if id != route.account_id || registration::audiences(&facts) != route.audiences {
        return Err("remote REQ account or audience changed".into());
    }
    let current = registration::endpoint_facts(&route.link, &facts, ticket.issued)?;
    let (repo, _) = registration::registration_ok(
        db,
        git,
        project_id,
        route.local_id,
        route.local(),
        &route.login,
        Some(&current),
    )?;
    let reverse = !route.parent;
    let i = usize::from(reverse);
    let path = lane(&route, &repo, reverse)?;
    let root = Path::new(repo.local_path.as_deref().unwrap());
    sync::shared::verify_req_sender_checkout(git, root, &repo)?;
    let mut confirm = |source: &LaneSource<'_>, generation: Option<Uuid>| {
        let name = ReqName::new(filename).map_err(exchange_error)?;
        let body = source
            .read(root, &artifact(&path, &name, Artifact::Body))?
            .ok_or("sender body is absent")?;
        let request = RequestRevision::new(route.approvals[i].binding(), &name, body.as_bytes());
        if request.body != expected {
            return Err("sender body changed; refresh the REQ before confirming".into());
        }
        let mut doc = route.documents[i]
            .get(&name)
            .cloned()
            .ok_or("send this REQ before confirming")?;
        if doc.observed.as_ref() != Some(&expected) {
            return Err(
                "the exact sender revision has not been observed on the remote REQ lane".into(),
            );
        }
        // On a renewed private lane, explicit confirmation can close an
        // already delivered body while leaving the marker in place.
        let public = route.approvals[i].audience() == Audience::ApprovedPublic;
        let marker = if !public && (generation.is_some() || route.renewed_private) {
            None
        } else if let LaneSource::Shared(snap) = source {
            let marker = artifact(&path, &name, Artifact::Marker);
            let text = source.read(root, &marker)?;
            if public
                && !snap.authored_in(
                    &source.relative(root, &marker)?,
                    MAX_MARKDOWN,
                    generation,
                    Some(&source.relative(root, &artifact(&path, &name, Artifact::Body))?),
                )?
            {
                None
            } else {
                marker_revision(text, &request.body)
            }
        } else {
            marker_revision(
                source.read(root, &artifact(&path, &name, Artifact::Marker))?,
                &request.body,
            )
        };
        doc.close = Some(QueuedClose {
            consent: route.consent_generation,
            request,
            via: CloseVia::SenderConfirmation,
            marker,
        });
        save_doc(db, &mut row, &ticket, root, i, &name, &doc)
    };
    if shared_lane::installed(db, &route)? {
        let git = &git_sync::github::for_repo(git, db, &repo, &ticket.credentials.login);
        let snap = Snapshot::fetch(db, git, &repo, root, &ticket.credentials.login)?;
        let installed =
            shared_lane::require_installed(&shared_lane::Scope::new(&route, reverse), &snap)?;
        confirm(&LaneSource::Shared(&snap), installed.generation())
    } else {
        let source = source_lane(git, root, route.local(), &path)?;
        source.with_clean_index(|| confirm(&LaneSource::Local(&source), None))
    }
}

fn find(db: &AppDb, project_id: i64, id: &str) -> Result<Row, String> {
    find_with(&db.conn.lock().unwrap(), project_id, id)
}

fn find_with(conn: &Connection, project_id: i64, id: &str) -> Result<Row, String> {
    if !id.starts_with(PREFIX) {
        return Err("remote REQ route is not registered in this project".into());
    }
    row_with(conn, id)?
        .filter(|row| row.installed.project_id == project_id)
        .ok_or_else(|| "remote REQ route is not registered in this project".into())
}

pub(crate) fn set_revoked(db: &AppDb, project_id: i64, id: &str) -> Result<(), String> {
    let mut probes = db.remote_req.0.lock().unwrap();
    let mut conn = db.conn.lock().unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let mut row = find_with(&tx, project_id, id)?;
    if !row.installed.revoked {
        row.installed.disarm();
        row.save(&tx)?;
        tx.commit().map_err(db_error)?;
        probes.retain(|key, probe| {
            key != id
                && !probe.review.as_ref().is_some_and(|c| {
                    c.local_id == row.installed.local_id
                        && c.link.route(false) == row.installed.link.route(false)
                })
        });
    }
    Ok(())
}

/// Authorize this exact currently visible authored document for the reviewed
/// public lane; neither future edits nor the other direction inherit consent.
pub(crate) fn publish_public(
    db: &AppDb,
    git: &GitBinary,
    project_id: i64,
    id: &str,
    filename: &str,
    sender: &str,
    expected: Revision,
    shared_review: Option<PublicReview>,
) -> Result<(), String> {
    if shared_lane::is_participant_route(id) {
        return shared_lane::approve_participant(
            db,
            git,
            project_id,
            id,
            filename,
            sender,
            expected,
            &shared_review.ok_or("review the exact public source revision first")?,
        );
    }
    let mut row = find(db, project_id, id)?;
    let route = &row.installed;
    if route.revoked {
        return Err("remote REQ route is revoked".into());
    }
    let reverse = if sender == route.link.server {
        false
    } else if sender == route.link.microservice {
        true
    } else {
        return Err("remote REQ document has the wrong sender".into());
    };
    let policy = sync::shared::specs_policy_guard(route.local_id);
    let _policy = policy.lock().unwrap();
    let (ticket, facts) = current_facts(db, &row)?;
    let evidence = registration::endpoint_facts(&route.link, &facts, ticket.issued)?;
    let (repo, _) = registration::registration_ok(
        db,
        git,
        project_id,
        route.local_id,
        route.local(),
        &route.login,
        Some(&evidence),
    )?;
    if registration::check_facts(&route.link, route.local(), &route.login, &facts)?
        != (
            route.account_id,
            super::super::exchange::Audience::ApprovedPublic,
            true,
        )
        || registration::audiences(&facts) != route.audiences
        || route.approvals[usize::from(reverse)].audience() != exchange::Audience::ApprovedPublic
    {
        return Err("the remote REQ route does not have a verified public audience".into());
    }
    let dir = lane(route, &repo, reverse)?;
    let root = Path::new(repo.local_path.as_deref().unwrap());
    let name = ReqName::new(filename).map_err(exchange_error)?;
    if shared_lane::installed(db, route)? {
        let scope = shared_lane::Scope::new(route, reverse);
        owner_binding_current(db, route)?;
        let git = &git_sync::github::for_repo(git, db, &repo, &ticket.credentials.login);
        registration::canonical(db, git, &route.link)?;
        let snap = Snapshot::fetch(db, git, &repo, root, &ticket.credentials.login)?;
        shared_lane::require_installed(&scope, &snap)?;
        return shared_lane::PublicAuthor {
            db,
            auth: &ticket.credentials,
            repo_id: repo.id,
            account_id: route.account_id,
        }
        .approve(
            &scope,
            &snap,
            &name,
            expected,
            &shared_review.ok_or("review the exact public source revision first")?,
            |key, value| {
                with_authority(
                    db,
                    &ticket.credentials,
                    Some((&route.key()?, &ticket)),
                    true,
                    |conn, _| {
                        row.verify_checkout(conn, root)?;
                        put_setting(conn, key, value)
                    },
                )
            },
        );
    }
    if shared_review.is_some() {
        return Err("the public source route changed; review the document again".into());
    }
    let source = source_lane(git, root, route.local(), &dir)?;
    let kind = if route.side(reverse) == Side::Sender {
        Artifact::Body
    } else {
        Artifact::Response
    };
    source.with_clean_index(|| {
        if revision(read(root, &artifact(&dir, &name, kind))?.as_deref()).as_ref()
            != Some(&expected)
        {
            return Err("remote REQ document changed; review it again".into());
        }
        row.installed.public_documents[usize::from(reverse)].insert(name, expected);
        save_authorized(db, &mut row, &ticket.credentials, Some(&ticket), Some(root))
    })
}

pub(crate) fn list(
    db: &AppDb,
    git: &GitBinary,
    project_id: i64,
) -> Result<Vec<RouteStatus>, String> {
    let auth = credentials(&db.conn.lock().unwrap())?;
    let mut routes = rows(db)?
        .into_iter()
        .filter(|r| r.installed.project_id == project_id)
        .map(|row| {
            let r = row.installed;
            let repo = db.get_repository(r.local_id).ok();
            let public = r
                .approvals
                .iter()
                .any(|a| a.audience() == exchange::Audience::ApprovedPublic);
            let public_shared = public && shared_lane::installed(db, &r).unwrap_or(false);
            let mut requests = Vec::new();
            for reverse in [false, true] {
                let direction = r.link.route(reverse);
                let is_sender = r.side(reverse) == Side::Sender;
                let i = usize::from(reverse);
                let dir = repo.as_ref().and_then(|repo| lane(&r, repo, reverse).ok());
                let root = repo
                    .as_ref()
                    .and_then(|repo| repo.local_path.as_deref())
                    .map(Path::new);
                let mut names: BTreeSet<ReqName> = r.documents[i].keys().cloned().collect();
                if let (Some(root), Some(dir)) = (root, &dir) {
                    if let Ok(local) = list_names(root, dir) {
                        names.extend(local);
                    }
                }
                for name in names {
                    let doc = r.documents[i].get(&name);
                    let current = |kind| {
                        root.zip(dir.as_deref()).and_then(|(root, dir)| {
                            read(root, &artifact(dir, &name, kind))
                                .ok()
                                .flatten()
                                .map(|s| Revision::of(s.as_bytes()))
                        })
                    };
                    let body = current(Artifact::Body);
                    if body.is_none() && doc.and_then(|d| d.observed.as_ref()).is_none() {
                        continue;
                    }
                    let mut public_review = None;
                    let mut public_path = None;
                    let public_candidate = if public_shared && !r.revoked && auth.ready() {
                        root.and_then(|root| {
                            let scope = shared_lane::Scope::new(&r, reverse);
                            let (path, hash, review) = shared_lane::public_candidate(
                                git, root, &scope, &name, r.local_id, &auth,
                            )
                            .ok()
                            .flatten()?;
                            public_path = Some(path);
                            public_review = Some(review);
                            Some(hash)
                        })
                    } else if public && !public_shared && !r.revoked {
                        let authored = if is_sender {
                            body.clone()
                        } else {
                            current(Artifact::Response)
                        };
                        authored.filter(|hash| r.public_documents[i].get(&name) != Some(hash))
                    } else {
                        None
                    };
                    let observed = doc.and_then(|d| d.observed.as_ref());
                    requests.push(RequestStatus {
                        filename: name.as_str().into(),
                        sender: direction.sender.clone(),
                        recipient: direction.recipient.clone(),
                        revision: if is_sender && !r.revoked && observed == body.as_ref() {
                            observed.cloned()
                        } else {
                            None
                        },
                        closing: doc.is_some_and(|d| d.close.is_some()),
                        responded: doc.is_some_and(|d| {
                            let response = if is_sender {
                                d.response.as_ref()
                            } else {
                                d.reply.as_ref()
                            };
                            response.is_some_and(|response| Some(&response.body) == observed)
                        }),
                        public_candidate,
                        public_path,
                        public_review,
                    });
                }
            }
            Ok(RouteStatus {
                id: r.key()?,
                writer: r.local().into(),
                server: r.link.server.clone(),
                microservice: r.link.microservice.clone(),
                outbox: r.local_lane(!r.parent)?,
                inbox: r.local_lane(r.parent)?,
                status: r.status,
                revoked: r.revoked,
                participant: false,
                requests,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    routes.extend(shared_lane::participant_statuses(db, git, project_id)?);
    Ok(routes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_transfers_name_their_repository_and_direction() {
        use SyncIssueCode::{PeerChannelFailed, SharedFetchFailed, SharedPushFailed};
        for (error, code, subject, detail) in [
            (
                "a/s → b/m: REQ read b/m/sdh/req-exchange: Auth: git fetch structural ref failed: x",
                SharedFetchFailed,
                "b/m",
                "Auth: git fetch structural ref failed: x",
            ),
            (
                "a/s → b/m: b/m → a/s: moved; a/s → b/m: REQ write a/s/sdh/req-exchange: push not dispatched: Auth: no token",
                SharedPushFailed,
                "a/s",
                "Auth: no token",
            ),
            (
                "a/s → b/m: b/m → a/s: remote REQ shared push already dispatched; refetch before retry: Auth: git push failed: 403",
                SharedPushFailed,
                "a/s",
                "Auth: git push failed: 403",
            ),
            (
                "a/s → b/m: cannot fetch topology anchor: o/anchor/dev: Auth: git fetch structural ref failed: x",
                SharedFetchFailed,
                "o/anchor",
                "Auth: git fetch structural ref failed: x",
            ),
            ("a/s: Auth: git fetch failed: x", SharedFetchFailed, "a/s", "Auth: git fetch failed: x"),
            (
                "a/s → b/m: REQ exchange ref moved; refetch and retry",
                PeerChannelFailed,
                "Remote REQ",
                "a/s → b/m: REQ exchange ref moved; refetch and retry",
            ),
        ] {
            let issue = issue(error.into());
            assert_eq!((issue.code, issue.subject.as_str()), (code, subject), "{error}");
            assert_eq!(issue.detail.as_deref(), Some(detail));
        }
    }

    #[test]
    fn revocation_status_is_completion_only_when_every_flag_is_done() {
        assert_eq!(revocation_status(&[true, true], &[true, true]), "revoked");
        // Every partial combination — including the budget-deferred path
        // where the exchange half already completed — is pending work, and
        // the operator-facing string must not claim otherwise.
        assert_eq!(revocation_status(&[false, true], &[true, true]), "revoking");
        assert_eq!(revocation_status(&[true, true], &[true, false]), "revoking");
        assert_eq!(revocation_status(&[false, false], &[true, true]), "revoking");
        assert_eq!(revocation_status(&[true, true], &[false, false]), "revoking");
        assert_eq!(revocation_status(&[false, false], &[false, false]), "revoking");
    }

    #[test]
    fn slow_exchange_withdrawal_leaves_time_for_the_other_direction() {
        let issued = Instant::now();
        let deadline = issued + Duration::from_secs(90);
        let mut next_pass = BTreeMap::new();
        let (order, reserve) = revocation_schedule(&mut next_pass, "route-a", 2);
        let source_deadline = deadline - reserve;
        assert_eq!(source_deadline - issued, Duration::from_secs(30));
        assert_eq!(revocation_schedule(&mut next_pass, "route-b", 1).1, EXCHANGE_RESERVE);
        assert_eq!(revocation_schedule(&mut next_pass, "route-c", 0).1, Duration::ZERO);
        let now = std::cell::Cell::new(source_deadline);
        let mut attempts = Vec::new();
        let mut done = [false; 2];
        for_each_pending_exchange(
            order,
            done,
            deadline,
            || now.get(),
            |reverse, cutoff| {
                attempts.push(reverse);
                if !reverse {
                    assert_eq!(cutoff - now.get(), Duration::from_secs(45));
                    // The first attempt exhausts its slice and remains pending.
                    now.set(cutoff);
                } else {
                    assert_eq!(cutoff - now.get(), Duration::from_secs(15));
                    done[usize::from(reverse)] = true;
                }
            },
        );
        assert_eq!(attempts, [false, true]);
        assert_eq!(done, [false, true]);

        let (retry_order, _) = revocation_schedule(&mut next_pass, "route-a", 1);
        assert_eq!(retry_order, [true, false]);
        now.set(deadline);
        let renewed_deadline = deadline + Duration::from_secs(90);
        for_each_pending_exchange(
            retry_order,
            done,
            renewed_deadline,
            || now.get(),
            |reverse, cutoff| {
                assert_eq!(cutoff, renewed_deadline);
                attempts.push(reverse);
                done[usize::from(reverse)] = true;
            },
        );
        assert_eq!(attempts, [false, true, false]);
        assert_eq!(done, [true, true]);
    }

    #[test]
    fn revocation_retries_give_slow_source_and_each_exchange_direction_a_full_attempt() {
        let mut next_pass = BTreeMap::new();
        let start = Instant::now();
        let lifetime = Duration::from_secs(90);
        let required_source_time = Duration::from_secs(55);
        let mut source_completed_on = None;
        let mut full_exchange_attempts = Vec::new();
        for attempt in 0..4 {
            let issued = start + lifetime * attempt;
            let deadline = issued + lifetime;
            let (order, exchange_reserve) = revocation_schedule(&mut next_pass, "route", 2);
            let source_deadline = deadline - exchange_reserve;
            if source_completed_on.is_none() && issued + required_source_time < source_deadline {
                source_completed_on = Some(attempt);
            }
            // Both exchanges are still pending. Even if the source uses its
            // entire reservation, each exchange gets a full slot in turn.
            let now = std::cell::Cell::new(source_deadline);
            for_each_pending_exchange(
                order,
                [false; 2],
                deadline,
                || now.get(),
                |reverse, cutoff| {
                    if cutoff - now.get() >= EXCHANGE_RESERVE {
                        full_exchange_attempts.push((attempt, reverse));
                    }
                    now.set(cutoff);
                },
            );
        }
        assert_eq!(source_completed_on, Some(1));
        assert_eq!(full_exchange_attempts, [(0, false), (2, true)]);
        assert_eq!(revocation_schedule(&mut next_pass, "route", 2).0, [false, true]);
    }

}
