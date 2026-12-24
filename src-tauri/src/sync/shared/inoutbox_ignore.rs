//! The publication index deliberately respects ignores. Diagnose independently,
//! using names only, and never use a path, rule or line number from the UI.
use super::*;
use crate::models::{IgnoreFix, IgnoreProposal};
use crate::sync::gitignore::{is_link, managed_span, read_ignore, render_ignore};
use crate::sync::peer_channels::remote_req_artifact;
use crate::sync::topology::remote_req;
use sha2::{Digest, Sha256};

pub(super) fn exact_rule(line: &str) -> bool {
    matches!(
        line.strip_prefix('/').unwrap_or(line),
        "docs/InOutBox" | "docs/InOutBox/" | "docs/InOutBox/*" | "docs/InOutBox/**"
    )
}

pub(super) fn is_diagnostic(issue: &SyncIssue) -> bool {
    matches!(
        issue.code,
        Code::InoutboxIgnored | Code::InoutboxIgnoreRisk | Code::InoutboxIgnoreCheckFailed
    )
}

fn legacy_rule(line: &str) -> bool {
    let rule = line.strip_prefix('/').unwrap_or(line);
    SHARED_UNIGNORED_LINES.iter().any(|path| {
        *path != "docs/InOutBox/" && (*path == rule || path.strip_prefix("docs/") == Some(rule))
    }) || matches!(rule, ".sdh/" | STRUCTURE_REL_PATH | ".sdh/requests/")
}

const DOCS: &str = "docs/InOutBox";
const MESSAGES: &[&str] = &[
    "REQ-000_probe.md",
    "REQ-000_probe.response.md",
    "REQ-000_probe.impl.md",
    "NOTE-000_probe.md",
    "NOTE-000_probe.done.md",
    "HANDOFF-000_probe.md",
    "HANDOFF-000_probe.done.md",
    "ANNOUNCE-000_probe.md",
    "ANNOUNCE-000_probe.md.ack/sdh-probe",
];
const PACTS: &[&str] = &[
    "PACT-000_probe.md",
    "PACT-000_probe.ack.md",
    "PACT-000_probe.impl.md",
];

/// A missing component is fine for a probe. Never follow a symlink/junction,
/// including in a probe's parents. Git itself does not descend into links.
fn safe_name(root: &Path, name: &str) -> Result<bool, String> {
    let mut path = root.to_owned();
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        if matches!(part, "" | "." | "..") || part.contains(['\\', ':', '\0']) {
            return Ok(false);
        }
        path.push(part);
        match path.symlink_metadata() {
            Ok(m) if is_link(&m) => return Ok(false),
            Ok(m) if parts.peek().is_none() => return Ok(m.is_file()),
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(false)
}

/// Values distinguish an actual new file from a probe. Only current,
/// configured peers own lanes; no scan of registries or legacy archives.
fn candidates(
    git: &GitBinary,
    root: &Path,
    peers: &BTreeMap<String, bool>,
) -> Result<BTreeMap<String, bool>, String> {
    let mut paths = BTreeMap::new();
    if peers.is_empty() {
        return Ok(paths);
    }
    for (peer, remote) in peers {
        for (lane, probes) in [("outbox", MESSAGES), ("inbox", MESSAGES), ("pact", PACTS)] {
            for name in probes {
                if *remote && remote_req_artifact(name) {
                    continue;
                }
                let rel = format!("{DOCS}/{lane}/{peer}/{name}");
                if safe_name(root, &rel)? {
                    paths.insert(rel, false);
                }
            }
        }
    }
    // Intentionally NO --exclude-standard. -t distinguishes untracked '?'
    // from tracked paths, including a real file with a probe's exact name.
    let listing = git_bytes(
        git,
        root,
        &["ls-files", "-t", "-z", "--cached", "--others"],
        &["outbox", "inbox", "pact"].map(|lane| format!("{DOCS}/{lane}/")),
    )?;
    for rec in listing.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let rec = std::str::from_utf8(rec).map_err(|_| "invalid Git path")?;
        let (tag, path) = rec.split_once(' ').ok_or("invalid ls-files record")?;
        if tag != "?" {
            paths.remove(path);
            continue;
        }
        let mut parts = path.splitn(5, '/');
        let (Some("docs"), Some("InOutBox"), Some(lane), Some(peer), Some(name)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            continue;
        };
        let Some(remote) = peers.get(peer) else {
            continue;
        };
        if name.ends_with(".approved")
            || name.ends_with(".conflict")
            || name == "registry.md"
            || name.starts_with("archive/")
            || (*remote && lane != "pact" && remote_req_artifact(name))
        {
            continue;
        }
        if safe_name(root, path)? {
            paths.insert(path.to_owned(), true);
        }
    }
    Ok(paths)
}

/// Return a source safe for the UI. Only Git's exact root spelling can
/// participate in a deletion; never expose the user's home directory.
fn display_source(source: &str) -> String {
    let source = source.replace('\\', "/");
    if source.ends_with("/info/exclude") || source == "info/exclude" {
        ".git/info/exclude".into()
    } else if source == ".gitignore"
        || (source.starts_with("docs/")
            && source.ends_with("/.gitignore")
            && !source.contains("../"))
    {
        source
    } else {
        "core.excludesFile".into()
    }
}

type Rule = (String, u32, String);

/// Give Git a different work tree, not a different repository: keep its
/// config, info/exclude and global rules. Only ignore files on the probed
/// paths are needed; never copy (or read) the documents themselves.
fn preview_tree(
    root: &Path,
    rendered: &str,
    paths: &BTreeMap<String, bool>,
) -> Result<tempfile::TempDir, String> {
    let tree = tempfile::tempdir().map_err(|e| e.to_string())?;
    std::fs::write(tree.path().join(".gitignore"), rendered).map_err(|e| e.to_string())?;
    let parents: BTreeSet<_> = paths
        .keys()
        .flat_map(|p| p.match_indices('/').map(move |(i, _)| &p[..i]))
        .collect();
    for dir in parents {
        if !safe_name(root, &format!("{dir}/.gitignore"))? {
            return Err("unsafe nested .gitignore".into());
        }
        if let Some(bytes) = read_ignore(&root.join(dir))? {
            let target = tree.path().join(dir);
            std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            std::fs::write(target.join(".gitignore"), bytes).map_err(|e| e.to_string())?;
        }
    }
    Ok(tree)
}

/// A relative core.excludesFile would otherwise resolve inside the preview.
fn preview_excludes(git: &GitBinary, root: &Path) -> Result<Option<String>, String> {
    let out = run_with_stdin(
        git,
        root,
        &["config", "--null", "--path", "--get", "core.excludesFile"],
        vec![],
    )?;
    if out.status.code() == Some(1) && out.stderr.is_empty() {
        return Ok(None);
    }
    if !out.status.success() || !out.stderr.is_empty() {
        return Err("git config core.excludesFile failed".into());
    }
    let path = std::str::from_utf8(&out.stdout)
        .ok()
        .and_then(|s| s.strip_suffix('\0'))
        .ok_or("invalid core.excludesFile")?;
    if path.is_empty() || Path::new(path).is_absolute() {
        return Ok(None);
    }
    let absolute = std::path::absolute(root.join(path)).map_err(|e| e.to_string())?;
    Ok(Some(format!("core.excludesFile={}", absolute.display())))
}

pub(super) fn check(
    git: &GitBinary,
    root: &Path,
    paths: &BTreeMap<String, bool>,
) -> Result<BTreeMap<String, Rule>, String> {
    check_with_preview(git, root, paths, None)
}

/// -n includes non-matches: reject missing/truncated records just as we
/// reject a Git failure, instead of certifying a partially checked set.
fn check_with_preview(
    git: &GitBinary,
    root: &Path,
    paths: &BTreeMap<String, bool>,
    preview: Option<&str>,
) -> Result<BTreeMap<String, Rule>, String> {
    let mut matches = BTreeMap::new();
    if paths.is_empty() {
        return Ok(matches);
    }
    let mut input = Vec::new();
    for p in paths.keys() {
        input.extend_from_slice(p.as_bytes());
        input.push(0);
    }
    let tree = preview
        .map(|text| preview_tree(root, text, paths))
        .transpose()?;
    let mut args = Vec::new();
    let excludes;
    if let Some(tree) = &tree {
        args.extend([
            "--work-tree",
            tree.path().to_str().ok_or("invalid preview path")?,
        ]);
        excludes = preview_excludes(git, root)?;
        if let Some(setting) = &excludes {
            args.extend(["-c", setting.as_str()]);
        }
    }
    args.extend(["check-ignore", "-v", "-n", "-z", "--no-index", "--stdin"]);
    let out = run_with_stdin(git, root, &args, input)?;
    if !matches!(out.status.code(), Some(0 | 1)) || !out.stderr.is_empty() {
        return Err("git check-ignore failed".into());
    }
    let fields = std::str::from_utf8(&out.stdout)
        .map_err(|_| "invalid git check-ignore result")?
        .strip_suffix('\0')
        .ok_or("truncated git check-ignore result")?
        .split('\0')
        .collect::<Vec<_>>();
    if fields.len() != 4 * paths.len() {
        return Err("incomplete git check-ignore result".into());
    }
    for (path, rec) in paths.keys().zip(fields.chunks_exact(4)) {
        if rec[3] != path {
            return Err("unexpected git check-ignore path".into());
        }
        if rec[0].is_empty() || rec[2].starts_with('!') {
            continue;
        }
        let n = rec[1]
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or("invalid ignore line")?;
        matches.insert(path.clone(), (rec[0].to_owned(), n, rec[2].to_owned()));
    }
    Ok(matches)
}

fn may_fix(db: &AppDb, git: &GitBinary, repo: &Repository, root: &Path) -> bool {
    let (Some((login, _)), Some(gh), Ok(state)) = (
        remote_req::rule_proposal_account(db),
        repo.github_name.as_deref(),
        db.get_shared_state(repo.id),
    ) else {
        return false;
    };
    let Ok(import) = ss::read_shared_import_strict(db, repo.id) else {
        return false;
    };
    if import.disabling.is_some()
        || import.pending_join.is_some()
        || import.pending_join_probe.is_some()
        || state.shared_status.as_deref() == Some(SharedStatus::PendingApproval.as_str())
        || maintenance::verify_origin_urls(git, root, gh).is_err()
    {
        return false;
    }
    let admins = ss::AdminVerified::load(db);
    match (state.shared_mode, state.shared_role.as_deref()) {
        (true, Some("main")) => ss::can_enable_shared(gh, &login, &admins),
        (false, Some("contributor")) => {
            let pinned = import.pinned_dev_branch;
            matches!(
                ss::discover_structure(git, root, gh, pinned.as_deref(), &admins),
                Ok(DiscoverOutcome::Found(s, _))
                    if ss::derive_role(Some(&s), Some(&login)) == Some(Role::Contributor)
            )
        }
        _ => false,
    }
}

struct Inspection {
    file: Option<Vec<u8>>,
    branch: Option<String>,
    account: Option<(String, String)>,
    issues: Vec<SyncIssue>,
    preflight: SharedPreflight,
}

fn inspect(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    enabling: bool,
) -> Result<Inspection, String> {
    let root = repo_root(repo)?;
    let state = db.get_shared_state(repo.id).map_err(|e| e.to_string())?;
    let mut peers = BTreeMap::new();
    let vertical = db
        .vertical_inoutbox_neighbors(repo.id)
        .map_err(|e| e.to_string())?;
    for peer in db
        .peers_of_repo(repo.id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .chain(vertical)
    {
        let name = peer.canonical_folder_name();
        if peer.local_path.is_none()
            || matches!(name.as_str(), "" | "." | "..")
            || name.eq_ignore_ascii_case(".git")
            || name.contains(['/', '\\', ':', '\0'])
            || crate::sync::peer_channels::center_lane_conflict(db, repo, &peer).is_some()
        {
            continue;
        }
        peers.insert(name, remote_req::assigned(db, repo, &peer));
    }
    let file = read_ignore(&root)?;
    let bytes = file.as_deref().unwrap_or_default();
    let mut paths = candidates(git, &root, &peers)?;
    // Git reports only the winning rule. Skipping a managed hit would hide
    // an earlier user rule that becomes effective when the block is rebuilt.
    let (preview, old_span) = if enabling {
        paths.extend(
            probe_paths(state.share_specs)
                .into_iter()
                .map(|path| (path, false)),
        );
        let template = db
            .get_template_file("_global", ".gitignore.tmpl")
            .map_err(|e| e.to_string())?
            .map(|t| t.content)
            .unwrap_or_default();
        let shared = gitignore_template_for(&template, true, state.share_specs);
        let existing = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 in .gitignore")?;
        (
            Some(render_ignore(&shared, existing)?),
            managed_span(existing)?,
        )
    } else {
        (None, None)
    };
    let text = String::from_utf8_lossy(preview.as_deref().map(str::as_bytes).unwrap_or(bytes));
    let span = managed_span(&text)?;
    let lines = text.lines().collect::<Vec<_>>();
    let hits = check_with_preview(git, &root, &paths, preview.as_deref())?;
    let mut rules = BTreeMap::<Rule, bool>::new();
    let mut removable = BTreeMap::<u32, String>::new();
    let mut manual = BTreeSet::new();
    for (path, (source, n, pattern)) in &hits {
        let channel = path.starts_with("docs/InOutBox/");
        let managed = source == ".gitignore" && span.as_ref().is_some_and(|s| s.contains(n));
        let line = if source == ".gitignore" {
            *lines
                .get((*n - 1) as usize)
                .ok_or(".gitignore changed during check")?
        } else {
            pattern
        };
        // The renderer removes the old span and appends the new block.
        // Consent and removal must refer to the original checkout, including
        // user lines that followed the old block.
        let line_no = match &old_span {
            Some(old) if source == ".gitignore" && !managed && n >= old.start() => {
                *n + (old.end() - old.start() + 1)
            }
            _ => *n,
        };
        if source == ".gitignore"
            && !managed
            && line == pattern
            && (if channel {
                exact_rule(line)
            } else {
                legacy_rule(line)
            })
        {
            removable.insert(line_no, line.to_owned());
        } else {
            manual.insert(format!("{}:{line_no} — {line}", display_source(source)));
        }
        *rules
            .entry((source.clone(), line_no, line.to_owned()))
            .or_default() |= paths[path];
    }
    let blocking_lines = removable
        .into_iter()
        .map(|(line_no, text)| IgnoreLine { line_no, text })
        .collect::<Vec<_>>();
    let account = remote_req::rule_proposal_account(db);
    let dev = db
        .get_autocommit_branch(repo.id)
        .map_err(|e| e.to_string())?;
    let branch = if enabling || !blocking_lines.is_empty() {
        current_branch(git, &root)?
    } else {
        None
    };
    let binding = (
        repo.id,
        &repo.github_name,
        repo.github_id,
        (&repo.local_path, &repo.role),
        repo.project_id,
        lifecycle_generation(repo.id, &root),
        &account,
        &branch,
        &dev,
        state.shared_mode,
        &state.shared_role,
        state.share_specs,
    );
    // An independent, visible file may have been published between the two
    // passes. Only a change to the *blocked* scope invalidates consent.
    paths.retain(|path, _| hits.contains_key(path));
    let digest = Sha256::digest(
        serde_json::to_vec(&(
            enabling,
            binding,
            &peers,
            &file,
            &preview,
            &paths,
            &hits,
            &blocking_lines,
        ))
        .map_err(|e| e.to_string())?,
    );
    let snapshot_id = format!("{digest:x}");
    let mut issues = vec![];
    if !enabling {
        let repair =
            !blocking_lines.is_empty() && branch.is_some() && may_fix(db, git, repo, &root);
        for ((source, line_no, text), real) in rules {
            let code = if real {
                Code::InoutboxIgnored
            } else {
                Code::InoutboxIgnoreRisk
            };
            let mut issue = repo_issue(code, repo).repo_id(repo.id);
            let line = IgnoreLine { line_no, text };
            let safe = repair && source == ".gitignore" && blocking_lines == [line.clone()];
            issue.ignore = Some(IgnoreProposal {
                repo_id: repo.id,
                source: display_source(&source),
                lines: vec![line],
                snapshot_id: safe.then(|| snapshot_id.clone()),
            });
            issues.push(issue);
        }
    }
    Ok(Inspection {
        file,
        branch,
        account,
        issues,
        preflight: SharedPreflight {
            blocking_lines,
            manual_rules: manual.into_iter().collect(),
            snapshot_id,
            missing_project: repo.project_id.is_none(),
            missing_dev_branch: dev.as_deref().is_none_or(|s| s.trim().is_empty()),
        },
    })
}

pub(super) fn diagnose(db: &AppDb, git: &GitBinary, repo: &Repository) -> Vec<SyncIssue> {
    if let Ok(state) = db.get_shared_state(repo.id) {
        if !matches!(state.shared_role.as_deref(), Some("main" | "contributor")) {
            return vec![];
        }
    }
    match inspect(db, git, repo, false) {
        Ok(report) => report.issues,
        Err(_) => vec![repo_issue(Code::InoutboxIgnoreCheckFailed, repo).repo_id(repo.id)],
    }
}

fn remove(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    report: &Inspection,
) -> Result<(), String> {
    let root = repo_root(repo)?;
    let path = root.join(".gitignore");
    let bytes = report.file.as_deref().ok_or("missing .gitignore")?;
    let mut tmp = tempfile::NamedTempFile::new_in(&root).map_err(|e| e.to_string())?;
    let mut drop = report.preflight.blocking_lines.iter().peekable();
    for (index, line) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
        if let Some(expected) = drop.next_if(|l| l.line_no == index as u32 + 1) {
            let raw = line.strip_suffix(b"\n").unwrap_or(line);
            if raw.strip_suffix(b"\r").unwrap_or(raw) != expected.text.as_bytes() {
                return Err(".gitignore line changed".into());
            }
        } else {
            tmp.write_all(line).map_err(|e| e.to_string())?;
        }
    }
    let permissions = path
        .symlink_metadata()
        .map_err(|e| e.to_string())?
        .permissions();
    if permissions.readonly() || drop.next().is_some() {
        return Err("cannot edit .gitignore".into());
    }
    tmp.as_file()
        .set_permissions(permissions)
        .map_err(|e| e.to_string())?;
    if report.branch != current_branch(git, &root)?
        || report.account != remote_req::rule_proposal_account(db)
        || report.file != read_ignore(&root)?
    {
        return Err(".gitignore or checkout changed; retry".into());
    }
    tmp.persist(path).map_err(|e| e.error.to_string())?;
    Ok(())
}

pub fn fix_inoutbox_ignore(
    db: &AppDb,
    git: &GitBinary,
    repo_id: i64,
    snapshot_id: &str,
) -> Result<IgnoreFix, String> {
    let guard = specs_policy_guard(repo_id);
    let _guard = guard.lock().unwrap();
    let repo = db.get_repository(repo_id).map_err(|e| e.to_string())?;
    let report = inspect(db, git, &repo, false)?;
    if !report
        .issues
        .iter()
        .any(|i| i.ignore.as_ref().and_then(|p| p.snapshot_id.as_deref()) == Some(snapshot_id))
    {
        return Ok(IgnoreFix {
            changed: false,
            issues: report.issues,
        });
    }
    remove(db, git, &repo, &report)?;
    Ok(IgnoreFix {
        changed: true,
        issues: diagnose(db, git, &repo),
    })
}

pub(super) fn preflight(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
) -> Result<SharedPreflight, String> {
    Ok(inspect(db, git, repo, true)?.preflight)
}

/// Called under the same guard as the mode switch. Never cascade a deletion:
/// an earlier duplicate may have become Git's effective rule.
pub(super) fn confirm_enable(
    db: &AppDb,
    git: &GitBinary,
    repo: &Repository,
    snapshot_id: &str,
) -> Result<Option<SharedPreflight>, String> {
    let report = inspect(db, git, repo, true)?;
    if report.preflight.snapshot_id != snapshot_id {
        return Ok(Some(report.preflight));
    }
    if !report.preflight.blocking_lines.is_empty() {
        maintenance::verify_origin_urls(
            git,
            &repo_root(repo)?,
            repo.github_name
                .as_deref()
                .ok_or("missing GitHub repository")?,
        )?;
        remove(db, git, repo, &report)?;
        let next = preflight(db, git, repo)?;
        if !next.blocking_lines.is_empty() || next.manual_rules != report.preflight.manual_rules {
            return Ok(Some(next));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::shared::test_support::{g, gb, write};
    use std::fs;
    use tempfile::TempDir;

    const REQ: &str = "docs/InOutBox/outbox/peer/REQ-012_real.md";
    const NOTE: &str = "docs/InOutBox/outbox/peer/NOTE-555_real.md";
    const RESPONSE: &str = "docs/InOutBox/inbox/peer/REQ-012_real.response.md";
    const MANAGED: &str =
        "# --- solo-dev-hub:begin ---\r\ndocs/InOutBox/*\r\n# --- solo-dev-hub:end ---\r\n";

    fn fixture(shared: bool) -> (TempDir, AppDb, Repository) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        g(dir, &["init", "-q", "-b", "dev"]);
        // Local URL only. No network access, even in a failing test.
        let origin = dir.parent().unwrap().join("origin.git");
        g(dir, &["remote", "add", "origin", origin.to_str().unwrap()]);
        g(
            dir,
            &[
                "config",
                "core.excludesFile",
                dir.join(".git/global").to_str().unwrap(),
            ],
        );
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        db.set_setting("github_login", "owner").unwrap();
        let project = db.create_project("test", None, "standard").unwrap();
        let bind = |slug, role, path: &Path| {
            let repo = db
                .upsert_repository(slug, None, None, None, None, None)
                .unwrap();
            let id = db.bump_repo_id(repo.id);
            db.assign_repository(id, Some(project.id), Some(role))
                .unwrap();
            db.set_repo_local_path(id, path.to_str()).unwrap();
            id
        };
        let id = bind("owner/api", "server", dir);
        bind("owner/peer", "client", &dir.join("other"));
        db.set_autocommit_branch(id, Some("dev")).unwrap();
        if shared {
            db.set_shared_mode(id, true).unwrap();
            db.set_shared_role(id, Some("main")).unwrap();
        }
        let repo = db.get_repository(id).unwrap();
        (tmp, db, repo)
    }

    #[test]
    #[ignore = "spawns git"]
    fn empty_lane_real_files_stale_consent_and_successive_duplicates() {
        let (tmp, db, repo) = fixture(true);
        let dir = tmp.path();
        let file = dir.join(".gitignore");
        let original = ".env\r\ndocs/InOutBox/*\r\n/docs/InOutBox/\n# keep  ";
        write(dir, ".gitignore", original);
        let probe = || inoutbox_ignore_issues(&db, &gb(), &repo);
        let first = probe();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].code, Code::InoutboxIgnoreRisk);
        assert_eq!(fresh_issues(repo.id, dir, first.clone()), first);
        assert_eq!(fresh_issues(repo.id, dir, first.clone()), first);
        let fix = |issues: &[SyncIssue]| {
            let p = issues[0].ignore.as_ref().unwrap();
            fix_inoutbox_ignore(&db, &gb(), repo.id, p.snapshot_id.as_ref().unwrap()).unwrap()
        };
        write(dir, REQ, "not returned");
        write(dir, RESPONSE, "not returned");
        write(dir, ".env", "not returned");
        let real = fix(&first);
        assert!(!real.changed);
        assert_eq!(real.issues[0].code, Code::InoutboxIgnored);
        assert!(!serde_json::to_string(&real)
            .unwrap()
            .contains("not returned"));
        g(dir, &["symbolic-ref", "HEAD", "refs/heads/other"]);
        let branch = fix(&real.issues);
        assert!(!branch.changed);
        bump_lifecycle_generation(repo.id, dir);
        let generation = fix(&branch.issues);
        assert!(!generation.changed);
        write(dir, ".gitignore", &format!("{original}X"));
        let refreshed = fix(&generation.issues);
        assert!(!refreshed.changed);
        assert_eq!(fs::read_to_string(&file).unwrap(), format!("{original}X"));
        let next = fix(&refreshed.issues);
        assert!(next.changed);
        assert_eq!(next.issues[0].ignore.as_ref().unwrap().lines[0].line_no, 2);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            ".env\r\ndocs/InOutBox/*\r\n# keep  X"
        );
        let done = fix(&next.issues);
        assert!(done.changed && done.issues.is_empty());
        assert_eq!(fs::read_to_string(file).unwrap(), ".env\r\n# keep  X");
        assert!(g(dir, &["ls-files"]).is_empty());
        let visible = g(dir, &["ls-files", "--others", "--exclude-standard"]);
        assert!(visible.contains(REQ) && visible.contains(RESPONSE) && !visible.contains(".env"));
    }

    #[test]
    #[ignore = "spawns git"]
    fn broad_nested_global_info_and_tracked_rules_never_arm_removal() {
        let (tmp, db, repo) = fixture(true);
        let dir = tmp.path();
        let probe = || inoutbox_ignore_issues(&db, &gb(), &repo);
        write(dir, REQ, "already tracked");
        g(dir, &["add", "--", REQ]);
        write(dir, ".gitignore", &format!("{REQ}\n"));
        assert!(probe().is_empty());
        write(dir, ".gitignore", "*\n");
        let pre = shared_mode_preflight(&db, &gb(), repo.id).unwrap();
        assert!(pre.blocking_lines.is_empty() && !pre.manual_rules.is_empty());
        assert!(probe()[0].ignore.as_ref().unwrap().snapshot_id.is_none());
        write(
            dir,
            ".gitignore",
            "docs/InOutBox/**/NOTE-*.md\n!**/NOTE-*.md\n",
        );
        write(dir, NOTE, "visible");
        assert!(probe().is_empty());
        write(dir, ".git/global", &format!("{RESPONSE}\n"));
        write(dir, RESPONSE, "ignored");
        write(dir, ".git/info/exclude", "**/*.md.ack/*\n");
        write(
            dir,
            "docs/InOutBox/outbox/peer/.gitignore",
            "NOTE-555_real.md\n",
        );
        let issues = probe();
        assert_eq!(issues.len(), 3, "{issues:?}");
        for source in [
            "docs/InOutBox/outbox/peer/.gitignore",
            "core.excludesFile",
            ".git/info/exclude",
        ] {
            assert!(
                issues.iter().any(|i| i
                    .ignore
                    .as_ref()
                    .is_some_and(|p| p.source == source && p.snapshot_id.is_none())),
                "{source}: {issues:?}"
            );
        }
        assert!(!serde_json::to_string(&issues)
            .unwrap()
            .contains(".git/global"));
    }

    #[test]
    #[ignore = "spawns git"]
    fn enable_previews_both_duplicate_orders_and_binds_original_line_numbers() {
        let (tmp, db, repo) = fixture(false);
        let dir = tmp.path();
        let file = dir.join(".gitignore");
        let confirm = |pre: &SharedPreflight| {
            enable_confirmed(&db, &gb(), repo.id, &pre.snapshot_id, false).unwrap()
        };
        let rule = "docs/InOutBox/*";
        let set_template = |extra: &str| {
            db.upsert_template_file(
                "_global",
                ".gitignore.tmpl",
                &format!("{rule}\n.env\n{extra}"),
                true,
            )
            .unwrap();
        };
        set_template("");
        let first = format!("# keep  \r\n{rule}\n{MANAGED}.env");
        write(dir, ".gitignore", &first);
        let before = shared_mode_preflight(&db, &gb(), repo.id).unwrap();
        assert_eq!(
            before.blocking_lines,
            [IgnoreLine {
                line_no: 2,
                text: rule.into()
            }]
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), first);

        let second = format!("# keep  \r\n{MANAGED}{rule}\n.env");
        write(dir, ".gitignore", &second);
        let after = confirm(&before).unwrap();
        assert_eq!(
            after.blocking_lines,
            [IgnoreLine {
                line_no: 5,
                text: rule.into()
            }]
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), second);
        assert!(!is_shared_repo(&db, repo.id));

        // Even without a checkout edit, a new template can change the verdict.
        set_template("!docs/InOutBox/*");
        let negated = confirm(&after).unwrap();
        assert!(negated.blocking_lines.is_empty() && negated.manual_rules.is_empty());
        assert_eq!(fs::read_to_string(&file).unwrap(), second);
        set_template("");
        let current = confirm(&negated).unwrap();
        assert_eq!(current.blocking_lines, after.blocking_lines);
        assert!(confirm(&current).is_none());
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            format!("# keep  \r\n{MANAGED}.env")
        );
    }

    #[test]
    #[ignore = "spawns git"]
    fn enable_preview_respects_user_negation_broad_rules_and_other_excludes() {
        let (tmp, db, repo) = fixture(false);
        let dir = tmp.path();
        let probe = |user: &str| {
            let original = format!("{user}{MANAGED}");
            write(dir, ".gitignore", &original);
            let pre = shared_mode_preflight(&db, &gb(), repo.id).unwrap();
            assert_eq!(
                fs::read_to_string(dir.join(".gitignore")).unwrap(),
                original
            );
            assert!(pre.blocking_lines.is_empty());
            pre.manual_rules
        };
        assert!(probe("docs/InOutBox/*\n!docs/InOutBox/*\n").is_empty());
        assert_eq!(
            probe("# keep\ndocs/InOutBox/*box/\n"),
            [".gitignore:2 — docs/InOutBox/*box/"]
        );

        g(dir, &["config", "core.excludesFile", ".git/global"]);
        write(dir, ".git/global", "**/REQ-*.md\n");
        write(dir, ".git/info/exclude", "**/PACT-*.md\n");
        write(dir, "docs/InOutBox/inbox/peer/.gitignore", "NOTE-*.md\n");
        let rules = probe("");
        for source in [
            "core.excludesFile",
            ".git/info/exclude",
            "docs/InOutBox/inbox/peer/.gitignore",
        ] {
            assert!(
                rules.iter().any(|r| r.starts_with(source)),
                "{source}: {rules:?}"
            );
        }
    }

    #[test]
    #[ignore = "spawns git"]
    fn preflight_binds_even_empty_consent_and_never_follows_a_duplicate() {
        let (tmp, db, repo) = fixture(false);
        let dir = tmp.path();
        let pre = shared_mode_preflight(&db, &gb(), repo.id).unwrap();
        assert!(pre.blocking_lines.is_empty());
        let confirm = |p: SharedPreflight| {
            enable_confirmed(&db, &gb(), repo.id, &p.snapshot_id, false).unwrap()
        };
        let rules = "docs/InOutBox/*\ndocs/InOutBox/*\n.env\n";
        write(dir, ".gitignore", rules);
        assert!(inoutbox_ignore_issues(&db, &gb(), &repo).is_empty());
        let current = confirm(pre).unwrap();
        assert_eq!(fs::read_to_string(dir.join(".gitignore")).unwrap(), rules);
        assert_eq!(current.blocking_lines[0].line_no, 2);
        let next = confirm(current).unwrap();
        assert_eq!(next.blocking_lines[0].line_no, 1);
        assert!(!is_shared_repo(&db, repo.id));
        assert!(confirm(next).is_none());
        assert!(is_shared_repo(&db, repo.id));
        assert_eq!(
            fs::read_to_string(dir.join(".gitignore")).unwrap(),
            ".env\n"
        );
    }

    #[test]
    #[ignore = "spawns git"]
    fn remote_assignment_excludes_only_req_and_render_preserves_user_bytes() {
        let (tmp, db, repo) = fixture(true);
        let dir = tmp.path();
        let peers = BTreeMap::from([("peer".to_owned(), true)]);
        write(
            dir,
            ".git/info/exclude",
            "/docs/remote-req/outbox/key/\n**/REQ-*.md\n",
        );
        write(dir, REQ, "remote");
        write(dir, RESPONSE, "remote");
        write(dir, "docs/remote-req/outbox/key/REQ-123.md", "remote");
        let paths = candidates(&gb(), dir, &peers).unwrap();
        assert!(!paths.keys().any(|p| p.contains("REQ-")));
        assert!(check(&gb(), dir, &paths).unwrap().is_empty());
        write(dir, NOTE, "still local");
        write(
            dir,
            ".git/info/exclude",
            "**/REQ-*.md\n**/NOTE-555_real.md\n",
        );
        let paths = candidates(&gb(), dir, &peers).unwrap();
        assert_eq!(
            check(&gb(), dir, &paths)
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            [NOTE]
        );
        let prefix = "# user  \r\n/docs/InOutBox/\r\n\r\n";
        let template = ".env\ndocs/InOutBox/*\ndocs/InOutBox/*";
        write(dir, ".gitignore", prefix);
        crate::sync::sync_gitignore_section(template, dir).unwrap();
        let shared = gitignore_template_for(template, true, false);
        crate::sync::sync_gitignore_section(&shared, dir).unwrap();
        let rendered = fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert!(rendered.starts_with(prefix));
        assert!(!rendered.contains("InOutBox/*"));
        assert!(rendered.contains(".env") && rendered.contains("docs/superpowers/"));
        let issues = inoutbox_ignore_issues(&db, &gb(), &repo);
        assert_eq!(issues[0].ignore.as_ref().unwrap().lines[0].line_no, 2);
    }
}
