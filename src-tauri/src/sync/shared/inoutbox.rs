//! Read-only view of already fetched InOutBox publications. The caller owns
//! fetch freshness, pair locks, route checks and destination write fences.

use super::*;
use crate::sync::edit_clocks::ClockEntry;
use crate::sync::requirements::ReqName;

mod aliases;

const DIR: &str = "docs/InOutBox";

pub(crate) fn allows_address(db: &AppDb, host: &Repository, name: &str) -> bool {
    aliases::Plan::read(db, host).is_ok_and(|plan| plan.allows(name))
}

#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    pub(crate) files: BTreeMap<String, Vec<u8>>,
    pub(crate) deleted: BTreeSet<String>,
    pub(crate) held: BTreeSet<String>,
    pub(crate) tips: BTreeMap<String, String>,
    pub(crate) readers: BTreeSet<String>,
    pub(crate) clocks: BTreeMap<String, ClockEntry>,
    // Physical legacy pairs remain eligible for exact duplicate cleanup,
    // never for delivery over a different canonical winner.
    pub(crate) legacy_clocks: BTreeMap<String, ClockEntry>,
    // Deletion times are part of the rollback fence, never a live revision.
    deleted_clocks: BTreeMap<String, ClockEntry>,
    // Canonical key -> proven physical publication (never a write target).
    projected: BTreeMap<String, String>,
    binding: Binding,
    structure: ProjectStructure,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Binding {
    id: i64,
    project: Option<i64>,
    role: Option<String>,
    github: String,
    github_id: Option<i64>,
    root: PathBuf,
    generation: u64,
    login: String,
    owner: bool,
    dev: String,
    branch: Option<String>,
    aliases: aliases::Plan,
}

impl Binding {
    fn read(db: &AppDb, git: &GitBinary, repo: &Repository, root: &Path) -> Result<Self, String> {
        let id = repo.id;
        let generation = lifecycle_generation(id, root);
        let live = db.get_repository(id).map_err(|e| e.to_string())?;
        if live.github_name != repo.github_name
            || live.github_id != repo.github_id
            || live.project_id != repo.project_id
            || live.role != repo.role
            || repo_root(&live)? != root
            || repo_root(repo)? != root
        {
            return Err("InOutBox repository binding changed".into());
        }
        let github = live.github_name.ok_or("no bound GitHub repository")?;
        let login = db.github_login().ok_or("no active GitHub login")?;
        let state = db.get_shared_state(id).map_err(|e| e.to_string())?;
        let import = ss::read_shared_import_strict(db, id)?;
        let owner = match state.shared_role.as_deref() {
            Some("main") if state.shared_mode => true,
            Some("contributor") => false,
            _ => return Err("no active shared membership".into()),
        };
        if import.disabling.is_some()
            || import.pending_join.is_some()
            || import.pending_join_probe.is_some()
            || state.shared_status.as_deref() == Some(SharedStatus::PendingApproval.as_str())
        {
            return Err("shared enrollment is changing".into());
        }
        let branch = own_branch_of(db, id);
        let dev = import
            .pinned_dev_branch
            .or_else(|| owner.then(|| branch.clone()).flatten())
            .filter(|b| ss::is_valid_branch_name(b))
            .ok_or("no trusted shared owner branch")?;
        if owner && branch.as_ref() != Some(&dev) {
            return Err("shared owner branch changed".into());
        }
        maintenance::verify_origin_urls(git, root, &github)?;
        // Git may perform a lazy network fetch even for `cat-file`. A
        // partial clone cannot provide this local-only proof.
        let keys = git_sync::run_ok(git, root, &["config", "--name-only", "--list"])?;
        if String::from_utf8_lossy(&keys.stdout).lines().any(|key| {
            key.eq_ignore_ascii_case("extensions.partialclone")
                || key.starts_with("remote.") && key.ends_with(".promisor")
        }) {
            return Err("InOutBox requires complete local objects".into());
        }
        if !git_sync::run_ok(git, root, &["replace", "-l"])?
            .stdout
            .is_empty()
        {
            return Err("cannot verify InOutBox with replacement objects".into());
        }
        Ok(Self {
            id,
            project: live.project_id,
            role: live.role,
            github,
            github_id: live.github_id,
            root: root.to_owned(),
            generation,
            login,
            owner,
            dev,
            branch,
            aliases: aliases::Plan::read(db, repo)?,
        })
    }

    fn check_membership(&self, structure: &ProjectStructure) -> Result<(), String> {
        let expected = if self.owner {
            Role::Main
        } else {
            Role::Contributor
        };
        if structure.main.dev_branch != self.dev
            || ss::derive_role(Some(structure), Some(&self.login)) != Some(expected)
        {
            return Err("current account is not enrolled on the bound owner branch".into());
        }
        Ok(())
    }
}

impl Snapshot {
    pub(super) fn allows_peer(&self, name: &str) -> bool {
        self.binding.aliases.allows(name)
    }

    // A removed participant or a rewound branch can leave a valid but older
    // winner. Remember proof, not document contents, across fetches/restarts.
    fn watermark(&mut self, db: &AppDb, record: bool) -> Result<(), String> {
        let key = format!(
            "inoutbox_seen/{}/{}/{}",
            self.binding.id,
            self.binding.github.to_ascii_lowercase(),
            self.binding.dev
        );
        let mut seen: BTreeMap<String, ClockEntry> = db
            .get_setting(&key)
            .map_err(|e| e.to_string())?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let mut changed = false;
        for (path, clock) in self.clocks.iter().chain(&self.deleted_clocks) {
            if let Some(source) = self.projected.get(path) {
                if seen.get(path).is_some_and(|old| old.del)
                    || seen.get(source).is_some_and(|old| {
                        old != clock && edit_clocks::pick_winner(old, clock) == old
                    })
                {
                    self.held.insert(path.clone());
                    continue;
                }
            }
            if let Some(old) = seen.get(path) {
                if old == clock {
                    continue;
                }
                if edit_clocks::pick_winner(old, clock) == old {
                    self.held.insert(path.clone());
                    continue;
                }
            }
            if record {
                seen.insert(path.clone(), clock.clone());
                changed = true;
            }
        }
        for path in seen.keys() {
            if !self.clocks.contains_key(path) && !self.deleted_clocks.contains_key(path) {
                self.held.insert(path.clone());
            }
        }
        for path in self.files.keys() {
            if companion(path).is_some_and(|(body, _)| self.held.contains(&body)) {
                self.held.insert(path.clone());
            }
        }
        self.files.retain(|path, _| !self.held.contains(path));
        self.deleted.retain(|p| !self.held.contains(p));
        self.clocks.retain(|p, _| !self.held.contains(p));
        self.deleted_clocks.retain(|p, _| !self.held.contains(p));
        if changed {
            db.set_setting(
                &key,
                &serde_json::to_string(&seen).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub(super) fn record(&mut self, db: &AppDb) -> Result<(), String> {
        self.watermark(db, true)
    }

    pub(super) fn writer_branch(&self) -> Option<&String> {
        if self.binding.owner {
            Some(&self.structure.main.dev_branch)
        } else {
            self.structure
                .participants
                .iter()
                .find(|p| ss::logins_equal(&p.login, &self.binding.login))
                .map(|p| &p.branch)
        }
    }

    pub(super) fn missing_member(&self) -> Option<crate::models::ExchangeHold> {
        holds::missing(&self.structure, &self.tips)
    }

    pub(crate) fn writable(&self, git: &GitBinary, root: &Path) -> bool {
        self.writer_branch().is_some_and(|b| {
            current_branch(git, root).ok().flatten().as_ref() == Some(b)
                && self.tips.get(b).is_some_and(|tip| {
                    git_sync::rev_parse(git, root, "HEAD")
                        .ok()
                        .flatten()
                        .as_ref()
                        == Some(tip)
                })
                && repo_ready(git, root)
                && require_committed_worktree_marker(git, root).is_ok()
        })
    }

    pub(crate) fn recheck(
        &self,
        db: &AppDb,
        git: &GitBinary,
        repo: &Repository,
        root: &Path,
    ) -> Result<(), String> {
        let binding = Binding::read(db, git, repo, root)?;
        if binding != self.binding {
            return Err("InOutBox source changed during proof".into());
        }
        // The structure and chronology are immutable at the same set of
        // SHAs. The trust record for a delegated administrator is not.
        ss::validate_structure(
            &self.structure,
            &binding.github,
            &ss::AdminVerified::load(db),
        )?;
        binding.check_membership(&self.structure)?;
        if maintenance::pin_enrolled(git, root, &self.structure)? != self.tips
            || lifecycle_generation(repo.id, root) != binding.generation
        {
            return Err("enrolled InOutBox refs changed during proof".into());
        }
        Ok(())
    }
}

type Tree = BTreeMap<String, String>;
type Files = BTreeMap<String, Option<edit_history::PublishedFile>>;

fn safe(path: &str) -> bool {
    (path.starts_with("docs/InOutBox/") || aliases::legacy_req(path))
        && !path.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| {
            let stem = part.split('.').next().unwrap_or_default();
            !part.is_empty()
                && !part.ends_with([' ', '.'])
                && !part.eq_ignore_ascii_case(".git")
                && (!ss::is_valid_login(stem) || ss::is_valid_request_login(stem))
        })
}

/// Keep non-blobs in the negative evidence. A gitlink or symlink on one
/// branch must not look like an absent copy of another branch's path.
fn inventory(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    scope: &[String],
    held: &mut BTreeSet<String>,
) -> Result<Tree, String> {
    let docs = git_bytes(git, root, &["ls-tree", "-z", tip], &["docs".into()])?;
    if !docs.is_empty() && !docs.starts_with(b"040000 tree ") {
        return Err("InOutBox parent is not a tree".into());
    }
    aliases::check_parents(git, root, tip, scope, held)?;
    let listing = git_bytes_batched(
        git,
        root,
        &[
            "--no-replace-objects",
            "--literal-pathspecs",
            "ls-tree",
            "-r",
            "-l",
            "-z",
            tip,
        ],
        scope,
    )?;
    let mut tree = Tree::new();
    let listing = std::str::from_utf8(&listing).map_err(|_| "non-UTF-8 InOutBox path")?;
    for row in listing.split_terminator('\0') {
        let (meta, path) = row.split_once('\t').ok_or("invalid InOutBox listing")?;
        let fields: Vec<_> = meta.split_ascii_whitespace().collect();
        if path == DIR {
            return Err("InOutBox root is not a tree".into());
        }
        if !path.starts_with("docs/InOutBox/") && !aliases::legacy_req(path) {
            if scope.iter().any(|dir| dir == path) {
                held.insert(path.to_owned());
            }
            continue;
        }
        match fields.as_slice() {
            ["100644" | "100755", "blob", oid, size]
                if safe(path)
                    && size
                        .parse::<usize>()
                        .is_ok_and(|n| n <= edit_clocks::MAX_BYTES)
                    && (uses_whole_file_clock(path) || *size == "0") =>
            {
                tree.insert(path.into(), (*oid).into());
            }
            _ => {
                held.insert(path.into());
            }
        }
    }
    Ok(tree)
}

/// Projection-level errors are already isolated by edit_history. If an
/// invalid object breaks a batch before projection (e.g. a symlink or an
/// oversized historic journal), isolate it without trusting another copy.
fn project(
    git: &GitBinary,
    root: &Path,
    published: &maintenance::PublishedChronology,
    tips: &BTreeMap<String, String>,
    scope: &[String],
    held: &BTreeSet<String>,
) -> Result<Files, String> {
    let dev = &tips[&published.structure.main.dev_branch];
    let unique: BTreeSet<_> = tips.values().cloned().collect();
    let read = |scope| {
        edit_history::published_files(
            git,
            root,
            dev,
            unique.clone(),
            scope,
            enrolled_editors(&published.structure),
            &published.origin,
        )
    };
    let failure = if held.is_empty() {
        match read(scope.to_vec()) {
            Ok(files) => return Ok(files),
            Err(error) => Some(error),
        }
    } else {
        None
    };
    // Include deleted paths as well as those in the current trees.
    let history = edit_history::scan(git, root, &unique, scope)?;
    let paths: BTreeSet<_> = history
        .iter()
        .flat_map(|c| c.changes.keys())
        .filter(|p| safe(p) && uses_whole_file_clock(p) && !held.contains(*p))
        .cloned()
        .collect();
    if paths.is_empty() {
        if let Some(error) = failure {
            return Err(error);
        }
    }
    let mut files = Files::new();
    let paths: Vec<_> = paths.into_iter().collect();
    let mut pending: Vec<_> = paths.chunks(64).collect();
    while let Some(group) = pending.pop() {
        match read(group.to_vec()) {
            Ok(recovered) => files.extend(recovered),
            Err(_) if group.len() == 1 => {
                files.insert(group[0].clone(), None);
            }
            Err(_) => {
                let (left, right) = group.split_at(group.len() / 2);
                pending.extend([left, right]);
            }
        }
    }
    Ok(files)
}

enum Receipt<'a> {
    Response,
    Intent,
    Ack(&'a str),
}

fn companion(path: &str) -> Option<(String, Receipt<'_>)> {
    if aliases::legacy_req(path) {
        let stem = path.strip_suffix(".response.md")?;
        return Some((format!("{stem}.md"), Receipt::Response));
    }
    let (lane, rest) = path.strip_prefix("docs/InOutBox/")?.split_once('/')?;
    let (peer, name) = rest.split_once('/')?;
    if !matches!(lane, "inbox" | "outbox") {
        return None;
    }
    let dir = format!("{DIR}/{lane}/{peer}");
    if let Some((body, key)) = name.split_once(".ack/") {
        return (body.starts_with("ANNOUNCE-")
            && body.ends_with(".md")
            && !body.contains('/')
            && (ss::is_valid_request_login(key)
                || lane == "outbox" && peer.eq_ignore_ascii_case(key)))
        .then(|| (format!("{dir}/{body}"), Receipt::Ack(key)));
    }
    if let Some(stem) = name.strip_suffix(".response.md") {
        let body = ReqName::parse(&format!("{stem}.md"))?;
        return Some((format!("{dir}/{}", body.as_str()), Receipt::Response));
    }
    let body = ReqName::from_marker(name)?;
    Some((format!("{dir}/{}", body.as_str()), Receipt::Intent))
}

/// A companion is not another LWW register on the body. The same published
/// tree must still contain both winners. Check the body's revision, not just
/// the bytes, even on a second branch that never observed an A -> B -> A.
fn receipt_matches(
    git: &GitBinary,
    root: &Path,
    path: &str,
    tree: &Tree,
    winners: &Files,
    history: &[edit_history::HistoryCommit],
    readers: &BTreeSet<String>,
) -> Result<bool, String> {
    let Some((body, kind)) = companion(path) else {
        return Ok(false);
    };
    let Some(body_file) = winners.get(&body).and_then(Option::as_ref) else {
        return Ok(false);
    };
    let Some((body_oid, _)) = &body_file.content else {
        return Ok(false);
    };
    if tree.get(&body) != Some(body_oid) {
        return Ok(false);
    }
    let Some(index) = history.iter().rposition(|c| c.changes.contains_key(path)) else {
        return Ok(false);
    };
    let added = &history[index];
    let change = &added.changes[path];
    if !change.after.as_ref().is_some_and(|b| b.oid == tree[path])
        || history[index + 1..]
            .iter()
            .any(|c| c.changes.contains_key(&body))
    {
        return Ok(false);
    }
    match kind {
        Receipt::Ack(key) => {
            if change.before.is_some()
                || path.starts_with("docs/InOutBox/inbox/")
                    && (!ss::is_valid_request_login(key)
                        || !readers.contains(&key.to_ascii_lowercase()))
            {
                return Ok(false);
            }
            // A merge is not an addition. Follow the marker to its actual
            // add, including one delivered from the other parent.
            if added.parents.len() > 1 {
                let output = git_sync::run_ok(
                    git,
                    root,
                    &[
                        "--no-replace-objects",
                        "--literal-pathspecs",
                        "log",
                        "-1",
                        "--no-renames",
                        "--diff-filter=A",
                        "--format=%H",
                        &added.oid,
                        "--",
                        path,
                    ],
                )?;
                let add = std::str::from_utf8(&output.stdout)
                    .map_err(|e| e.to_string())?
                    .trim();
                return Ok(!add.is_empty()
                    && git_sync::blob_sha_at(git, root, add, path)?.as_ref() == tree.get(path)
                    && git_sync::blob_sha_at(git, root, add, &body)?.as_ref() == Some(body_oid)
                    && body_file.introduction.as_ref().is_some_and(|intro| {
                        git_sync::is_ancestor(git, root, intro, add).unwrap_or(false)
                    }));
            }
        }
        Receipt::Intent | Receipt::Response => {
            let Some(file) = winners.get(path).and_then(Option::as_ref) else {
                return Ok(false);
            };
            if file.content.as_ref().map(|(oid, _)| oid) != tree.get(path)
                || file.introduction.as_ref() != Some(&added.oid)
                || added.parents.len() > 1
            {
                return Ok(false);
            }
            if matches!(kind, Receipt::Intent)
                && (!path.starts_with("docs/InOutBox/outbox/")
                    || change.before.is_some()
                    || added.is_service_author())
            {
                return Ok(false);
            }
        }
    }
    let Some(last_body) = history[..=index]
        .iter()
        .rev()
        .find(|c| c.changes.contains_key(&body))
    else {
        return Ok(false);
    };
    if body_file.introduction.as_ref() == Some(&last_body.oid) {
        return Ok(true);
    }
    // A detached SDH delivery may not share the writer's lineage. In that
    // case the introduction tree must carry the exact verified body clock.
    let (oid, ledger) = pinned_mirror_file(git, root, &added.oid, &body)?;
    Ok(oid.as_ref() == Some(body_oid)
        && ledger.as_ref().and_then(|l| l.get(edit_clocks::FILE_KEY)) == Some(&body_file.clock))
}

pub(crate) fn snapshot(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    root: &Path,
) -> Result<Snapshot, String> {
    let binding = Binding::read(db, git, repo, root)?;
    let (published, tips) = maintenance::require_published_refs(db, git, repo, root)?;
    binding.check_membership(&published.structure)?;
    let scope = binding.aliases.scope();
    let mut held: BTreeSet<_> = published
        .origin
        .held
        .iter()
        .filter(|p| path_in_specs(p, &scope))
        .cloned()
        .collect();
    let mut trees = BTreeMap::new();
    for tip in tips.values().collect::<BTreeSet<_>>() {
        trees.insert(tip.clone(), inventory(git, root, tip, &scope, &mut held)?);
    }
    let mut winners = project(git, root, &published, &tips, &scope, &held)?;
    winners.retain(|p, _| p.starts_with("docs/InOutBox/") || aliases::legacy_req(p));
    let readers = enrolled_editors(&published.structure);
    let mut receipts = BTreeSet::new();
    for tree in trees.values() {
        for path in tree.keys() {
            if !uses_whole_file_clock(path) {
                receipts.insert(path.clone());
            } else {
                winners.entry(path.clone()).or_insert(None);
            }
        }
    }
    for (path, winner) in &winners {
        if winner.is_none() || !safe(path) {
            held.insert(path.clone());
        } else if winner.as_ref().is_some_and(|w| w.content.is_some()) && companion(path).is_some()
        {
            receipts.insert(path.clone());
        }
    }
    // A leaf on one tip cannot also be a parent on another. In particular
    // a link at a peer directory must veto its whole subtree.
    for path in winners.keys().chain(&receipts) {
        for (i, _) in path.match_indices('/') {
            let parent = &path[..i];
            if held.contains(parent) || trees.values().any(|tree| tree.contains_key(parent)) {
                held.insert(parent.into());
                held.insert(path.clone());
            }
        }
    }
    let mut files = BTreeMap::new();
    if !receipts.is_empty() {
        let mut proven = BTreeSet::new();
        for (tip, tree) in &trees {
            if receipts.iter().all(|p| !tree.contains_key(p)) {
                continue;
            }
            let history = edit_history::scan_first_parent(git, root, tip, &scope)?;
            for path in receipts.iter().filter(|p| tree.contains_key(*p)) {
                if receipt_matches(git, root, path, tree, &winners, &history, &readers)
                    .unwrap_or(false)
                {
                    proven.insert(path.clone());
                }
            }
        }
        for path in receipts {
            if !proven.contains(&path)
                || companion(&path).is_some_and(|(body, _)| held.contains(&body))
            {
                held.insert(path);
            } else if !uses_whole_file_clock(&path) && !held.contains(&path) {
                files.insert(path, Vec::new());
            }
        }
    }
    let mut deleted = BTreeSet::new();
    let mut clocks = BTreeMap::new();
    let mut deleted_clocks = BTreeMap::new();
    for (path, winner) in winners {
        if held.contains(&path) {
            continue;
        }
        if let Some(winner) = winner {
            if let Some((_, bytes)) = winner.content {
                clocks.insert(path.clone(), winner.clock);
                files.insert(path, bytes);
            } else {
                deleted_clocks.insert(path.clone(), winner.clock);
                deleted.insert(path);
            }
        }
    }
    let legacy_clocks = clocks
        .iter()
        .filter(|(p, _)| aliases::legacy_req(p))
        .map(|(p, c)| (p.clone(), c.clone()))
        .collect();
    let mut result = Snapshot {
        files,
        deleted,
        held,
        tips,
        readers,
        clocks,
        legacy_clocks,
        deleted_clocks,
        projected: BTreeMap::new(),
        binding,
        structure: published.structure,
    };
    aliases::project(&mut result, git, root)?;
    result.recheck(db, git, repo, root)?;
    result.watermark(db, false)?;
    Ok(result)
}

#[cfg(test)]
pub(super) mod tests {
    use super::test_support::*;
    use super::*;

    const BODY: &str = "docs/InOutBox/inbox/client/REQ-001_a.md";
    const RESPONSE: &str = "docs/InOutBox/inbox/client/REQ-001_a.response.md";
    const HELPER: &str = "docs/InOutBox/outbox/client/REQ-002_helper.md";
    const INTENT: &str = "docs/InOutBox/outbox/client/REQ-002_helper.impl.md";
    const ANN: &str = "docs/InOutBox/inbox/client/ANNOUNCE-001.md";

    fn commit(dir: &Path, at: &str, message: &str) -> String {
        g(dir, &["add", "-A"]);
        g(dir, &["commit", "-qm", message, "--date", at]);
        g(dir, &["rev-parse", "HEAD"])
    }

    // Build published trees directly: no merge driver, fetch or sync pass.
    pub(in crate::sync::shared) fn activated() -> TwoInstalls {
        let fx = two_installs();
        let (db, id, dir) = (&fx.main_db, fx.main_repo, &fx.main_dir);
        db.set_shared_mode(id, true).unwrap();
        db.set_shared_role(id, Some("main")).unwrap();
        let mut structure = ss::build_structure(db, id, "Owner", None).unwrap();
        structure.participants.push(ss::Participant {
            login: "helper".into(),
            branch: "helper-dev".into(),
            band_start: 500_000,
        });
        ss::write_structure_if_changed(dir, &structure).unwrap();
        for login in ["Owner", "helper"] {
            write_own_app_version(dir, login).unwrap();
        }
        let base = commit(dir, "2025-01-01T00:00:00Z", "enroll");
        let protocol = edit_clocks::ProtocolFile {
            chronology: RECOVERED_CHRONOLOGY_VERSION,
            activated_at: "2025-01-01T00:01:00Z".into(),
            baseline_commit: base,
            disputed_reqs: None,
        };
        write(
            dir,
            PROTOCOL_PATH,
            &serde_json::to_string(&protocol).unwrap(),
        );
        g(dir, &["add", PROTOCOL_PATH]);
        let author = format!("{SDH_COMMIT_NAME} <{SDH_COMMIT_EMAIL}>");
        g(
            dir,
            &[
                "commit",
                "-qm",
                ACTIVATION_SUBJECT,
                "-m",
                "SDH-Participant: Owner",
                "--author",
                &author,
            ],
        );
        write(dir, BODY, "original");
        write(dir, RESPONSE, "answer");
        write(dir, ANN, "announcement");
        commit(dir, "2025-01-01T00:02:00Z", "publish");
        g(dir, &["branch", "helper-dev"]);
        write(dir, &format!("{ANN}.ack/Owner"), "");
        let dev = commit(dir, "2025-01-01T00:03:00Z", "ack");
        g(dir, &["update-ref", "refs/remotes/origin/dev", &dev]);
        g(dir, &["switch", "-q", "helper-dev"]);
        write(dir, HELPER, "helper only");
        write(dir, INTENT, "");
        write(dir, &format!("{ANN}.ack/helper"), "");
        let helper = commit(dir, "2025-01-01T00:04:00Z", "helper");
        g(
            dir,
            &["update-ref", "refs/remotes/origin/helper-dev", &helper],
        );
        fx
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn published_aliases_keep_original_proofs_without_reviving_a_closed_req() {
        let fx = activated();
        let (db, dir) = (&fx.main_db, &fx.main_dir);
        let host = db.get_repository(fx.main_repo).unwrap();
        let peer = db
            .insert_local_repository("client", "client", host.project_id, Some("client"))
            .unwrap();
        db.update_repo_description(peer.id, "current").unwrap();
        let legacy = "docs/client-requirements/client/REQ-003.md";
        let body = "docs/InOutBox/inbox/current/REQ-003.md";
        let reply = "docs/InOutBox/inbox/current/REQ-003.response.md";
        let gone = "docs/InOutBox/inbox/current/REQ-004.md";
        let conflict = "docs/InOutBox/inbox/current/REQ-005.md";
        write(dir, legacy, "request");
        write(
            dir,
            "docs/client-requirements/client/REQ-003.response.md",
            "reply",
        );
        write(dir, "docs/InOutBox/pact/client/PACT-001.md", "terms");
        write(dir, gone, "removed");
        write(dir, conflict, "new");
        commit(dir, "2025-01-01T00:05:00Z", "publish");
        std::fs::remove_file(dir.join(gone)).unwrap();
        commit(dir, "2025-01-01T00:06:00Z", "close");
        write(dir, "docs/client-requirements/current/REQ-004.md", "stale");
        write(dir, "docs/client-requirements/current/REQ-005.md", "old");
        let tip = commit(dir, "2025-01-01T00:07:00Z", "legacy");
        g(dir, &["update-ref", "refs/remotes/origin/helper-dev", &tip]);
        write(dir, legacy, "draft");
        let mut view = snapshot(db, &gb(), &host, dir).unwrap();
        assert_eq!(view.files[body], b"request");
        assert_eq!(view.files[reply], b"reply");
        assert_eq!(
            view.files["docs/InOutBox/outbox/current/REQ-002_helper.md"],
            b"helper only"
        );
        assert_eq!(
            view.files["docs/InOutBox/pact/current/PACT-001.md"],
            b"terms"
        );
        assert!(!view
            .files
            .keys()
            .any(|p| p.ends_with(".impl.md") || p.contains(".ack/")));
        assert!(view.deleted.contains(gone));
        assert!(view.held.contains(conflict));
        for path in [legacy, gone, conflict] {
            assert!(!view.files.contains_key(path));
        }
        assert_eq!(std::fs::read(dir.join(legacy)).unwrap(), b"draft");
        assert!(!dir.join(body).exists());
        view.record(db).unwrap();
        db.update_repo_description(peer.id, "renamed-again")
            .unwrap();
        assert!(view.recheck(db, &gb(), &host, dir).is_err());
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn status_reads_a_busy_pair_and_names_an_unproven_one() {
        use crate::commands::sync::{peer_channels_for, project_requirements_for, status_probe};
        let fx = activated();
        let (db, dir) = (&fx.main_db, &fx.main_dir);
        let mate = db.create_project("Mate", None, "standard").unwrap().id;
        let add = |name: &str, project: i64, role: &str| {
            let root = fx._tmp.path().join(name);
            std::fs::create_dir(&root).unwrap();
            let repo = db
                .insert_local_repository(root.to_str().unwrap(), name, Some(project), Some(role))
                .unwrap();
            (db.get_repository(db.bump_repo_id(repo.id)).unwrap(), root)
        };
        let (client, root) = add("client", fx.project_id, "client");
        let (mate, _) = add("mate", mate, "server");
        let host = db.get_repository(fx.main_repo).unwrap();
        db.add_peer_link(mate.id, host.id).unwrap();
        write(&root, "docs/InOutBox/outbox/api/REQ-001_a.md", "original");
        let view = snapshot(db, &gb(), &host, dir).unwrap();
        assert!(crate::sync::reply_proof::verified(
            db,
            &client,
            &host,
            "REQ-001_a.md",
            b"original",
            None,
            view.clocks.get(BODY),
            view.clocks.get(RESPONSE),
            true,
        ));
        let read = || {
            let row = project_requirements_for(db, fx.project_id)
                .unwrap()
                .into_iter()
                .find(|r| r.filename == "REQ-001_a.md")
                .unwrap();
            let channel = peer_channels_for(db, fx.project_id).unwrap().remove(0);
            (row.status, row.expected_revision, channel.status)
        };
        let idle = read();
        assert_eq!((idle.0.as_str(), idle.2.as_str()), ("responded", "synced"));
        assert!(idle.1.is_some());

        let guards = [client.id, mate.id, host.id].map(specs_policy_guard);
        let busy = guards.each_ref().map(|g| g.lock().unwrap());
        assert_eq!(read(), idle, "a busy checkout keeps its proven status");
        drop(busy);

        let advance = {
            let dir = dir.clone();
            move || {
                g(&dir, &["commit", "--allow-empty", "-qm", "move"]);
                g(
                    &dir,
                    &["update-ref", "refs/remotes/origin/helper-dev", "HEAD"],
                );
            }
        };
        let mut left = 1;
        let once = advance.clone();
        status_probe::set(Some(Box::new(move || {
            if left > 0 {
                left -= 1;
                once();
            }
        })));
        let moved = read();
        assert_eq!(
            (moved.0.as_str(), moved.2.as_str()),
            ("responded", "synced")
        );
        status_probe::set(Some(Box::new(advance)));
        let unproven = ("unverified".into(), None, "unverified".into());
        assert_eq!(read(), unproven);
        status_probe::set(None);

        db.set_setting("github_login", "stranger").unwrap();
        assert_eq!(read(), unproven, "no snapshot can be read");
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn helper_only_publication_and_ack_union_ignore_dirty_pre_protocol_checkout() {
        let fx = activated();
        let (db, dir) = (&fx.main_db, &fx.main_dir);
        let repo = db.get_repository(fx.main_repo).unwrap();
        g(dir, &["switch", "-qc", "other", "master"]);
        write(dir, HELPER, "other branch");
        let other = commit(dir, "2025-01-01T00:05:00Z", "unrelated");
        g(dir, &["update-ref", "refs/remotes/origin/other", &other]);
        write(dir, HELPER, "staged");
        g(dir, &["add", HELPER]);
        let index = g(dir, &["write-tree"]);
        write(dir, HELPER, "draft");
        let view = snapshot(db, &gb(), &repo, dir).unwrap();
        assert_eq!(view.files[HELPER], b"helper only");
        assert!(view.files[INTENT].is_empty());
        assert_eq!(view.files[RESPONSE], b"answer");
        assert_eq!(
            view.readers,
            BTreeSet::from(["owner".into(), "helper".into()])
        );
        for key in ["Owner", "helper"] {
            assert!(view.files[&format!("{ANN}.ack/{key}")].is_empty());
        }
        assert_eq!(view.tips.len(), 2);
        assert_eq!(
            view.clocks[HELPER].h,
            edit_clocks::value_hash(b"helper only")
        );
        assert_eq!(g(dir, &["rev-parse", "HEAD"]), other);
        assert_eq!(g(dir, &["write-tree"]), index);
        assert_eq!(std::fs::read(dir.join(HELPER)).unwrap(), b"draft");
        view.recheck(db, &gb(), &repo, dir).unwrap();
        g(
            dir,
            &["update-ref", "refs/remotes/origin/helper-dev", &other],
        );
        assert!(view.recheck(db, &gb(), &repo, dir).is_err());
        g(
            dir,
            &[
                "update-ref",
                "refs/remotes/origin/helper-dev",
                &view.tips["helper-dev"],
            ],
        );
        db.set_setting("github_login", "stranger").unwrap();
        assert!(view.recheck(db, &gb(), &repo, dir).is_err());
        db.set_setting("github_login", "Owner").unwrap();
        g(
            dir,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/Other/api.git",
            ],
        );
        assert!(snapshot(db, &gb(), &repo, dir).is_err());
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn stale_receipts_do_not_follow_a_reverted_body_and_absence_is_not_deletion() {
        let fx = activated();
        let (db, dir) = (&fx.main_db, &fx.main_dir);
        let repo = db.get_repository(fx.main_repo).unwrap();
        write(dir, BODY, "change");
        write(dir, ANN, "change");
        std::fs::remove_file(dir.join(HELPER)).unwrap();
        commit(dir, "2025-01-01T00:05:00Z", "change");
        write(dir, BODY, "original");
        write(dir, ANN, "announcement");
        let helper = commit(dir, "2025-01-01T00:06:00Z", "revert");
        g(
            dir,
            &["update-ref", "refs/remotes/origin/helper-dev", &helper],
        );
        let mut view = snapshot(db, &gb(), &repo, dir).unwrap();
        assert!(view.held.contains(RESPONSE));
        assert!(view.held.contains(INTENT));
        assert!(!view.files.contains_key(RESPONSE));
        assert!(!view.files.keys().any(|p| p.contains(".ack/")));
        assert_eq!(view.files[BODY], b"original");
        assert_eq!(view.deleted, BTreeSet::from([HELPER.into()]));
        assert!(!view.clocks.contains_key(HELPER));
        view.record(db).unwrap();
        g(
            dir,
            &["update-ref", "refs/remotes/origin/helper-dev", "HEAD~2"],
        );
        let rewound = snapshot(db, &gb(), &repo, dir).unwrap();
        for path in [HELPER, INTENT, BODY, RESPONSE, ANN] {
            assert!(rewound.held.contains(path), "{path}");
            assert!(!rewound.files.contains_key(path));
            assert!(!rewound.clocks.contains_key(path));
        }
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn invalid_journal_link_and_missing_winner_hold_only_their_paths() {
        let fx = activated();
        let (db, dir) = (&fx.main_db, &fx.main_dir);
        let repo = db.get_repository(fx.main_repo).unwrap();
        let link = "docs/InOutBox/outbox/client/link";
        let nested = "docs/InOutBox/outbox/client/extra/info.txt";
        let oversized = "docs/InOutBox/outbox/client/REQ-003.md";
        let lost = "docs/InOutBox/outbox/client/REQ-004.md";
        write(dir, oversized, "not enough evidence");
        write(
            dir,
            &edit_clocks::encoded_ledger_path(oversized).unwrap(),
            &" ".repeat(edit_clocks::MAX_BYTES + 1),
        );
        write(dir, nested, "independent");
        write(dir, lost, "winner");
        commit(dir, "2025-01-01T00:07:00Z", "manual");
        write(dir, lost, "older");
        g(dir, &["add", lost]);
        let blob = g(dir, &["rev-parse", &format!("HEAD:{HELPER}")]);
        g(
            dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("120000,{blob},{link}"),
            ],
        );
        g(
            dir,
            &[
                "commit",
                "-qm",
                "late arrival",
                "--date",
                "2025-01-01T00:06:00Z",
            ],
        );
        g(
            dir,
            &["update-ref", "refs/remotes/origin/helper-dev", "HEAD"],
        );
        let view = snapshot(db, &gb(), &repo, dir).unwrap();
        for path in [oversized, lost, link] {
            assert!(view.held.contains(path), "{path}");
            assert!(!view.files.contains_key(path) && !view.deleted.contains(path));
        }
        assert_eq!(view.files[nested], b"independent");
        assert_eq!(view.files[HELPER], b"helper only");
    }
}
