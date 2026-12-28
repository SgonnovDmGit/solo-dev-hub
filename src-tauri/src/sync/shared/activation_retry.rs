//! Local chronology obstructions are never inputs to publication.

use super::{
    current_branch, git_bytes, git_bytes_batched, git_sync, ls_tree_with_modes, run_with_stdin,
    GitBinary, ACTIVATION_SUBJECT, PROTOCOL_PATH, SDH_COMMIT_EMAIL, SDH_COMMIT_NAME,
};
use crate::sync::edit_clocks::{
    check_clock_parents, parse_protocol, read_worktree_file, ClockLedger, CLOCKS_DIR,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(super) struct Residue {
    pub(super) checkout: PathBuf,
    pub(super) branch: String,
    common: PathBuf,
    git_dir: PathBuf,
    blobs: BTreeMap<String, String>,
}

impl Residue {
    pub(super) fn paths(&self) -> impl Iterator<Item = &String> {
        self.blobs.keys()
    }

    pub(super) fn in_checkout(&self, root: &Path) -> bool {
        root.canonicalize().is_ok_and(|path| path == self.checkout)
    }

    pub(super) fn verify(&self, git: &GitBinary) -> Result<(), String> {
        if git_sync::transport::git_path(git, &self.checkout, "--show-toplevel")? != self.checkout
            || git_sync::transport::git_path(git, &self.checkout, "--git-common-dir")?
                != self.common
            || git_sync::transport::git_path(git, &self.checkout, "--absolute-git-dir")?
                != self.git_dir
        {
            return Err("activation checkout binding changed".into());
        }
        if current_branch(git, &self.checkout)?.as_deref() != Some(self.branch.as_str()) {
            return Err("activation checkout switched branches".into());
        }
        if !super::repo_ready(git, &self.checkout) {
            return Err("activation checkout has an operation in progress".into());
        }
        let current = current_blobs(git, &self.checkout)?;
        if let Some(path) = self
            .blobs
            .keys()
            .chain(current.keys())
            .find(|p| self.blobs.get(*p) != current.get(*p))
        {
            return Err(format!(
                "{path}: activation residue changed while preparing the checkout"
            ));
        }
        Ok(())
    }

    pub(super) fn overlaps(&self, git: &GitBinary, incoming: &str) -> Result<bool, String> {
        let paths: Vec<_> = self.paths().cloned().collect();
        let tree = ls_tree_with_modes(git, &self.checkout, incoming, &paths)?;
        Ok(!tree.is_empty())
    }

    // Git can refuse an untracked/ignored obstruction even on a fast-forward.
    // Keep a durable copy before entering Git, and never restore over new data.
    pub(super) fn with_room(
        &self,
        git: &GitBinary,
        install: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        self.verify(git)?;
        let paths: Vec<_> = self.paths().cloned().collect();
        preserve_before_checkout(
            git,
            &self.checkout,
            &self.common,
            &self.blobs,
            &[],
            &paths,
            false,
            install,
        )
    }
}

/// Called only for a checkout update to a fully proved published tree.
pub(super) fn adopt_published(
    git: &GitBinary,
    checkout: &Path,
    head: &str,
    target: &str,
    install: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    let paths = obstructed(git, checkout, head, target)?;
    let before = ls_tree_with_modes(git, checkout, head, &paths)?;
    let incoming = ls_tree_with_modes(git, checkout, target, &paths)?;
    let index = index_entries(git, checkout, &paths)?;
    let mut backups = BTreeMap::new();
    for path in &paths {
        let Some((mode, oid)) = incoming.get(path) else {
            continue;
        };
        if mode != "100644" || before.get(path) == incoming.get(path) {
            continue;
        }
        let stages = index.split(|b| *b == 0).filter_map(|entry| {
            let split = entry.iter().position(|b| *b == b'\t')?;
            (&entry[split + 1..] == path.as_bytes()).then_some(&entry[..split])
        });
        let expected = before
            .get(path)
            .map(|(mode, oid)| format!("{mode} {oid} 0"));
        if !stages.eq(expected.as_deref().map(str::as_bytes)) {
            continue;
        }
        if path == PROTOCOL_PATH && before.contains_key(path) {
            continue;
        }
        check_artifact_parents(checkout, path)?;
        let meta = match fs::symlink_metadata(checkout.join(path)) {
            Ok(meta) if meta.file_type().is_file() => meta,
            Ok(_) => continue,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{path}: {e}")),
        };
        #[cfg(unix)]
        if path != PROTOCOL_PATH {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 != 0 {
                continue;
            }
        }
        let _ = meta;
        backups.insert(path.clone(), oid.clone());
    }
    if backups.is_empty() {
        return install();
    }
    let found = raw_blobs(git, checkout, checkout, backups.keys())?;
    let foreign: Vec<_> = found
        .iter()
        .filter(|(path, blob)| !before.contains_key(*path) && backups.get(*path) != Some(*blob))
        .map(|(path, _)| path)
        .collect();
    let outdated = outdated_journals(git, checkout, &foreign, &incoming)?;
    // The marker is disposable checkout metadata, even if it is invalid. Any
    // other file can hold local work: only move an exact incoming copy or a
    // journal that has none to describe.
    let backups: BTreeMap<_, _> = found
        .into_iter()
        .filter(|(path, blob)| {
            path == PROTOCOL_PATH || backups.get(path) == Some(blob) || outdated.contains(path)
        })
        .collect();
    if backups.is_empty() {
        return install();
    }
    let root = checkout.canonicalize().map_err(|e| e.to_string())?;
    if git_sync::transport::git_path(git, checkout, "--show-toplevel")? != root {
        return Err("chronology checkout binding changed".into());
    }
    let common = git_sync::transport::git_path(git, &root, "--git-common-dir")?;
    let exact = !backups.contains_key(PROTOCOL_PATH) && outdated.is_empty();
    preserve_before_checkout(
        git, &root, &common, &backups, &index, &paths, exact, install,
    )
}

/// T-000353: journals this checkout wrote before the published chronology, and
/// Git never had. They kept the folder behind GitHub for good. When the document
/// has no local edits, its journal describes none either: the published one
/// replaces it, and the backup under `.git` stays.
fn outdated_journals(
    git: &GitBinary,
    checkout: &Path,
    paths: &[&String],
    incoming: &BTreeMap<String, (String, String)>,
) -> Result<BTreeSet<String>, String> {
    let prefix = format!("{CLOCKS_DIR}/");
    let mut documents = BTreeMap::new();
    for path in paths.iter().filter(|path| path.starts_with(&prefix)) {
        let bytes = super::cat_blob(git, checkout, &incoming[*path].1)?;
        documents.insert(*path, ClockLedger::parse_at(&bytes, path)?.file);
    }
    if documents.is_empty() {
        return Ok(BTreeSet::new());
    }
    let files: Vec<_> = documents.values().cloned().collect();
    let status = git_bytes_batched(
        git,
        checkout,
        &[
            "--no-optional-locks",
            "--literal-pathspecs",
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ],
        &files,
    )?;
    let edited: BTreeSet<_> = status
        .split(|b| *b == 0)
        .filter_map(|record| record.get(3..))
        .collect();
    Ok(documents
        .into_iter()
        .filter(|(_, file)| !edited.contains(file.as_bytes()))
        .map(|(path, _)| path.to_string())
        .collect())
}

/// The marker and every file the update replaces that differs from the index.
/// The mirror writes a neighbour's contracts into the checkout; when the same
/// bytes arrive in a commit, Git refuses to replace them with themselves.
fn obstructed(
    git: &GitBinary,
    checkout: &Path,
    head: &str,
    target: &str,
) -> Result<Vec<String>, String> {
    let names = |raw: Vec<u8>| -> Vec<String> {
        // A name that is not UTF-8 stays an ordinary obstruction for Git.
        raw.split(|b| *b == 0)
            .filter(|name| !name.is_empty())
            .filter_map(|name| String::from_utf8(name.to_vec()).ok())
            .collect()
    };
    let diff = [
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        "--name-only",
        "--diff-filter=AMT",
    ];
    let incoming = names(git_bytes(
        git,
        checkout,
        &[&diff[..], &[head, target]].concat(),
        &[],
    )?);
    let mut paths = BTreeSet::from([PROTOCOL_PATH.to_owned()]);
    if !incoming.is_empty() {
        let args = [
            "--literal-pathspecs",
            "ls-files",
            "-z",
            "--modified",
            "--others",
        ];
        paths.extend(names(git_bytes_batched(git, checkout, &args, &incoming)?));
    }
    Ok(paths.into_iter().collect())
}

fn check_artifact_parents(root: &Path, path: &str) -> Result<(), String> {
    if path.contains('/') {
        check_clock_parents(root, path)?;
    }
    Ok(())
}

fn index_entries(git: &GitBinary, checkout: &Path, paths: &[String]) -> Result<Vec<u8>, String> {
    git_bytes_batched(
        git,
        checkout,
        &["--literal-pathspecs", "ls-files", "-z", "--stage"],
        paths,
    )
}

fn preserve_before_checkout(
    git: &GitBinary,
    checkout: &Path,
    common: &Path,
    blobs: &BTreeMap<String, String>,
    index: &[u8],
    paths: &[String],
    // The moved files are byte for byte what `install` brings.
    exact: bool,
    install: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    let backup = tempfile::Builder::new()
        .prefix("sdh-activation-retry-")
        .tempdir_in(common)
        .map_err(|e| e.to_string())?
        .keep();
    let mut moved = Vec::new();
    let result = (|| {
        // The marker goes last, so a partially interrupted relocation is
        // still discoverable on the next pass.
        let others = blobs.keys().filter(|p| p.as_str() != PROTOCOL_PATH);
        for rel in others.chain(blobs.get_key_value(PROTOCOL_PATH).map(|(p, _)| p)) {
            check_artifact_parents(checkout, rel)?;
            let from = checkout.join(rel);
            let to = backup.join(rel);
            fs::create_dir_all(to.parent().ok_or("invalid activation backup path")?)
                .map_err(|e| e.to_string())?;
            fs::rename(&from, &to).map_err(|e| format!("{rel}: {e}"))?;
            moved.push(rel);
        }
        // Compare the moved bytes rather than trusting the time-of-check.
        if raw_blobs(git, checkout, &backup, moved.iter().copied())? != *blobs {
            return Err("activation residue changed during relocation".into());
        }
        if index_entries(git, checkout, paths)? != index {
            return Err("the index changed during chronology relocation".into());
        }
        install()
    })();
    if matches!(result, Ok(true)) {
        if exact {
            let _ = fs::remove_dir_all(backup);
        }
        return result;
    }
    let mut unrestored = Vec::new();
    for rel in moved.into_iter().rev() {
        let from = backup.join(rel);
        let dest = checkout.join(rel);
        // A hard link is an atomic no-clobber restore on the same volume.
        if check_artifact_parents(checkout, rel).is_err() || fs::hard_link(&from, &dest).is_err() {
            unrestored.push(rel.as_str());
        } else if fs::remove_file(&from).is_ok() {
            let mut parent = from.parent();
            while let Some(dir) = parent.filter(|p| *p != backup) {
                if fs::remove_dir(dir).is_err() {
                    break;
                }
                parent = dir.parent();
            }
        }
    }
    if !unrestored.is_empty() {
        return Err(format!(
            "{}; activation artifacts retained at {}: {}",
            result.err().unwrap_or_else(|| "checkout changed".into()),
            backup.display(),
            unrestored.join(", ")
        ));
    }
    let _ = fs::remove_dir(backup);
    result
}

/// List exactly the untracked metadata. A tracked, staged, ignored, symlinked
/// or unmapped path is not a disposable artifact.
fn current_blobs(git: &GitBinary, checkout: &Path) -> Result<BTreeMap<String, String>, String> {
    let raw = git_bytes(
        git,
        checkout,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignored=traditional",
        ],
        &[PROTOCOL_PATH.into(), CLOCKS_DIR.into()],
    )?;
    let mut paths = BTreeSet::new();
    let raw = std::str::from_utf8(&raw).map_err(|_| "non-UTF-8 activation residue path")?;
    for record in raw.split('\0').filter(|r| !r.is_empty()) {
        let Some(path) = record.strip_prefix("?? ") else {
            return Err(format!("activation residue is not untracked: {record}"));
        };
        if path != PROTOCOL_PATH && !path.starts_with(&format!("{CLOCKS_DIR}/")) {
            return Err(format!("unrecognized activation residue: {path}"));
        }
        paths.insert(path.to_string());
    }
    if !paths.contains(PROTOCOL_PATH) {
        return Err(format!(
            "{PROTOCOL_PATH}: activation marker is not untracked"
        ));
    }
    raw_blobs(git, checkout, checkout, &paths)
}

fn raw_blobs<'a>(
    git: &GitBinary,
    checkout: &Path,
    base: &Path,
    paths: impl IntoIterator<Item = &'a String>,
) -> Result<BTreeMap<String, String>, String> {
    let paths: Vec<_> = paths.into_iter().collect();
    let mut input = String::new();
    for rel in &paths {
        if rel.contains(['\r', '\n']) {
            return Err("invalid activation artifact path".into());
        }
        check_artifact_parents(base, rel)?;
        let p = base.join(rel);
        if !fs::symlink_metadata(&p)
            .map_err(|e| format!("{rel}: {e}"))?
            .is_file()
        {
            return Err(format!("{rel}: not a regular activation artifact"));
        }
        let full = p.to_str().ok_or("non-UTF-8 activation artifact path")?;
        #[cfg(windows)]
        let full = if let Some(unc) = full.strip_prefix(r"\\?\UNC\") {
            format!("//{}", unc.replace('\\', "/"))
        } else {
            full.strip_prefix(r"\\?\")
                .unwrap_or(full)
                .replace('\\', "/")
        };
        if full.contains(['\r', '\n']) {
            return Err("invalid activation checkout path".into());
        }
        input.push_str(full.as_ref());
        input.push('\n');
    }
    let o = run_with_stdin(
        git,
        checkout,
        &["hash-object", "--no-filters", "--stdin-paths"],
        input.into_bytes(),
    )?;
    let hashes = String::from_utf8_lossy(&o.stdout);
    if !o.status.success() || hashes.lines().count() != paths.len() {
        return Err(format!(
            "cannot verify activation artifact bytes: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    Ok(paths
        .into_iter()
        .cloned()
        .zip(hashes.lines().map(str::to_owned))
        .collect())
}

pub(super) fn detect(
    git: &GitBinary,
    checkout: &Path,
    owner_tip: &str,
    owner_login: &str,
) -> Result<Option<Residue>, String> {
    let marker = checkout.join(PROTOCOL_PATH);
    match fs::symlink_metadata(&marker) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{PROTOCOL_PATH}: {e}")),
        Ok(_) => {}
    }
    check_clock_parents(checkout, PROTOCOL_PATH)?;
    let marker = read_worktree_file(checkout, PROTOCOL_PATH, Some(4096))?
        .ok_or("activation marker disappeared")?;
    let protocol = parse_protocol(&marker)?;
    let baseline = &protocol.baseline_commit;
    if !matches!(baseline.len(), 40 | 64)
        || !baseline.bytes().all(|b| b.is_ascii_hexdigit())
        || chrono::DateTime::parse_from_rfc3339(&protocol.activated_at).is_err()
        || !git_sync::is_ancestor(git, checkout, baseline, owner_tip)?
    {
        return Err(format!("{PROTOCOL_PATH}: unverified activation parent"));
    }
    let checkout = checkout.canonicalize().map_err(|e| e.to_string())?;
    let branch = current_branch(git, &checkout)?.ok_or("activation checkout is detached")?;
    let blobs = current_blobs(git, &checkout)?;
    let objects = git_sync::run_ok(
        git,
        &checkout,
        &[
            "fsck",
            "--connectivity-only",
            "--no-reflogs",
            "--unreachable",
            "--no-progress",
        ],
    )?;
    let commits: String = String::from_utf8_lossy(&objects.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("unreachable commit "))
        .flat_map(|l| [l, "\n"])
        .collect();
    if commits.is_empty() {
        return Err(format!("{PROTOCOL_PATH}: no previous activation candidate"));
    }
    let log = run_with_stdin(
        git,
        &checkout,
        &[
            "--no-replace-objects",
            "log",
            "--no-walk=unsorted",
            "--stdin",
            "-z",
            "--format=format:%H%x00%P%x00%an%x00%ae%x00%s%x00%(trailers:key=SDH-Participant,valueonly,separator=%x2C)",
        ],
        commits.into_bytes(),
    )?;
    if !log.status.success() {
        return Err(format!(
            "{PROTOCOL_PATH}: cannot read previous activation candidates"
        ));
    }
    let paths: Vec<_> = blobs.keys().cloned().collect();
    let fields: Vec<_> = log.stdout.split(|b| *b == 0).collect();
    let mut same_marker = None;
    for record in fields.chunks_exact(6) {
        if record[1] != baseline.as_bytes()
            || record[2] != SDH_COMMIT_NAME.as_bytes()
            || record[3] != SDH_COMMIT_EMAIL.as_bytes()
            || record[4] != ACTIVATION_SUBJECT.as_bytes()
            || !std::str::from_utf8(record[5])
                .is_ok_and(|login| super::ss::logins_equal(login.trim(), owner_login))
        {
            continue;
        }
        let sha = std::str::from_utf8(record[0]).map_err(|e| e.to_string())?;
        let tree = ls_tree_with_modes(git, &checkout, sha, &paths)?;
        if tree
            .get(PROTOCOL_PATH)
            .map(|(mode, oid)| (mode.as_str(), oid))
            != Some(("100644", &blobs[PROTOCOL_PATH]))
        {
            continue;
        }
        let unmatched = blobs.iter().find(|(rel, oid)| {
            tree.get(*rel)
                .is_none_or(|(mode, candidate)| mode != "100644" || candidate != *oid)
        });
        if let Some((rel, _)) = unmatched {
            same_marker = Some(rel);
        } else {
            return Ok(Some(Residue {
                common: git_sync::transport::git_path(git, &checkout, "--git-common-dir")?,
                git_dir: git_sync::transport::git_path(git, &checkout, "--absolute-git-dir")?,
                checkout,
                branch,
                blobs,
            }));
        }
    }
    Err(format!(
        "{}: bytes do not match a previous owner activation candidate",
        same_marker.map_or(PROTOCOL_PATH, String::as_str)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_sync::{FileChange, FileContent};
    use crate::sync::edit_clocks::render_protocol;
    use crate::sync::shared::test_support::{configure, g, gb, write};

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn residue_index_probe_keeps_exact_entries_with_windows_sized_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        g(root, &["init", "-qb", "dev"]);
        let paths: Vec<_> = (0..536)
            .map(|n| format!(".sdh/edit-clocks/v2/{n:04}-{}.json", "clock".repeat(28)))
            .collect();
        let staged = [&paths[0], &paths[paths.len() - 1]];
        for path in staged {
            write(root, path, "staged clock\n");
        }
        write(root, "private.txt", "independent staged file\n");
        g(root, &["add", "."]);
        let git = gb();
        let expected = git_bytes(
            &git,
            root,
            &["--literal-pathspecs", "ls-files", "-z", "--stage"],
            &[staged[0].clone(), staged[1].clone()],
        )
        .unwrap();
        assert_eq!(expected.iter().filter(|b| **b == 0).count(), 2);
        assert_eq!(index_entries(&git, root, &paths).unwrap(), expected);
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn a_journal_git_never_had_blocks_only_while_its_document_is_edited() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let git = gb();
        g(root, &["init", "-qb", "dev"]);
        configure(root);
        const TODO: &str = "docs/todo.md";
        const DONE: &str = "docs/done.md";
        let journal = |file: &str, src: &str| {
            let mut ledger = ClockLedger::new(file);
            let entry = crate::sync::edit_clocks::ClockEntry {
                h: "aa".into(),
                t: 1,
                src: src.into(),
                del: false,
            };
            ledger.stamp("h:v1", entry);
            ledger.serialize().unwrap()
        };
        let address = crate::sync::edit_clocks::ledger_path;
        for file in [TODO, DONE] {
            write(root, file, "one\n");
        }
        g(root, &["add", "."]);
        g(root, &["commit", "-qm", "base"]);
        let head = g(root, &["rev-parse", "HEAD"]);
        for file in [TODO, DONE] {
            write(root, &address(file), &journal(file, "published"));
        }
        g(root, &["add", "."]);
        g(root, &["commit", "-qm", "chronology"]);
        let target = g(root, &["rev-parse", "HEAD"]);
        let adopt = || {
            adopt_published(&git, root, &head, &target, || {
                git_sync::transport::install_current(&git, root, "dev", &head, &target)
            })
        };
        let read = |rel: &str| fs::read_to_string(root.join(rel)).unwrap();
        g(root, &["reset", "-q", "--hard", &head]);
        for file in [TODO, DONE] {
            write(root, &address(file), &journal(file, "local"));
        }

        write(root, TODO, "my edit\n");
        assert!(!adopt().is_ok_and(|installed| installed));
        assert_eq!(g(root, &["rev-parse", "HEAD"]), head);
        for file in [TODO, DONE] {
            assert_eq!(read(&address(file)), journal(file, "local"));
        }
        assert_eq!(read(TODO), "my edit\n");

        write(root, TODO, "one\n");
        assert!(adopt().unwrap());
        assert_eq!(g(root, &["rev-parse", "HEAD"]), target);
        assert_eq!(g(root, &["status", "--porcelain"]), "");
        let backup = fs::read_dir(root.join(".git"))
            .unwrap()
            .filter_map(Result::ok)
            .find(|item| {
                let name = item.file_name();
                name.to_string_lossy().starts_with("sdh-activation-retry-")
                    && item.path().join(address(TODO)).is_file()
            })
            .expect("the local journals are kept");
        for file in [TODO, DONE] {
            let kept = fs::read_to_string(backup.path().join(address(file))).unwrap();
            assert_eq!(kept, journal(file, "local"));
        }
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn files_equal_to_the_incoming_ones_do_not_block_the_update() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let git = gb();
        g(root, &["init", "-qb", "dev"]);
        configure(root);
        let api = "docs/server-api/api.md";
        let added = "docs/server-api/added.md";
        let other = "docs/server-api/other.md";
        write(root, api, "v1\n");
        write(root, other, "v1\n");
        write(root, "code.txt", "v1\n");
        g(root, &["add", "."]);
        g(root, &["commit", "-qm", "base"]);
        let head = g(root, &["rev-parse", "HEAD"]);
        write(root, api, "v2\n");
        write(root, added, "v2\n");
        write(root, other, "v2\n");
        g(root, &["add", "."]);
        g(root, &["commit", "-qm", "contracts"]);
        let target = g(root, &["rev-parse", "HEAD"]);
        let adopt = || {
            adopt_published(&git, root, &head, &target, || {
                git_sync::transport::install_current(&git, root, "dev", &head, &target)
            })
        };
        let read = |rel: &str| fs::read_to_string(root.join(rel)).unwrap();

        // What the mirror leaves behind: the neighbour's files, not committed.
        g(root, &["reset", "-q", "--hard", &head]);
        write(root, api, "v2\n");
        write(root, added, "v2\n");
        write(root, other, "my own edit\n");
        write(root, "code.txt", "my code\n");
        assert!(!adopt().is_ok_and(|installed| installed));
        assert_eq!(g(root, &["rev-parse", "HEAD"]), head);
        assert_eq!(read(api), "v2\n");
        assert_eq!(read(added), "v2\n");
        assert_eq!(read(other), "my own edit\n");

        write(root, other, "v1\n");
        assert!(adopt().unwrap());
        assert_eq!(g(root, &["rev-parse", "HEAD"]), target);
        assert_eq!(read(added), "v2\n");
        assert_eq!(read(other), "v2\n");
        assert_eq!(read("code.txt"), "my code\n");
        assert_eq!(g(root, &["status", "--porcelain"]), "M code.txt");
        let kept = |item: fs::DirEntry| {
            let name = item.file_name();
            name.to_string_lossy().starts_with("sdh-activation-retry-")
        };
        assert!(!fs::read_dir(root.join(".git"))
            .unwrap()
            .filter_map(Result::ok)
            .any(kept));
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn linked_checkout_restores_residue_on_refusal_then_installs_the_new_candidate() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let linked = temp.path().join("owner checkout");
        fs::create_dir(&root).unwrap();
        g(&root, &["init", "-qb", "other"]);
        configure(&root);
        write(&root, "README.md", "base\n");
        g(&root, &["add", "README.md"]);
        g(&root, &["commit", "-qm", "base"]);
        g(
            &root,
            &["worktree", "add", "-qb", "dev", linked.to_str().unwrap()],
        );
        let old = g(&linked, &["rev-parse", "HEAD"]);
        let original = render_protocol("2026-01-01T00:00:00Z", &old);
        let replacement = render_protocol("2026-01-02T00:00:00Z", &old);
        let git = gb();
        let build = |marker: &str| {
            git_sync::commit_files_onto_rev(
                &git,
                &root,
                &old,
                &[FileChange {
                    rel_path: PROTOCOL_PATH.into(),
                    content: Some(FileContent::Bytes(marker.as_bytes().to_vec())),
                }],
                &format!("{ACTIVATION_SUBJECT}\n\nSDH-Participant: Owner"),
                SDH_COMMIT_NAME,
                SDH_COMMIT_EMAIL,
            )
            .unwrap()
            .unwrap()
        };
        let abandoned = build(&original);
        let rebuilt = build(&replacement);
        assert_ne!(abandoned, rebuilt);
        write(&linked, PROTOCOL_PATH, &original);
        write(&linked, "private.txt", "staged\n");
        g(&linked, &["add", "private.txt"]);
        write(&linked, "private.txt", "working-copy\n");
        assert!(super::super::require_committed_worktree_marker(&git, &linked).is_err());
        let residue = detect(&git, &linked, &old, "owner").unwrap().unwrap();

        let install = |expected: &str| {
            residue.with_room(&git, || {
                git_sync::transport::install_activation_at(
                    &git, &root, &linked, "dev", expected, &rebuilt,
                )
            })
        };
        assert!(!install(&rebuilt).unwrap());
        assert_eq!(
            fs::read(linked.join(PROTOCOL_PATH)).unwrap(),
            original.as_bytes()
        );
        assert!(install(&old).unwrap());
        super::super::require_committed_worktree_marker(&git, &linked).unwrap();
        assert_eq!(g(&linked, &["rev-parse", "HEAD"]), rebuilt);
        assert_eq!(g(&root, &["rev-parse", "HEAD"]), old);
        assert_eq!(
            fs::read(linked.join(PROTOCOL_PATH)).unwrap(),
            replacement.as_bytes()
        );
        assert_eq!(g(&linked, &["show", ":private.txt"]), "staged");
        assert_eq!(
            fs::read(linked.join("private.txt")).unwrap(),
            b"working-copy\n"
        );
        assert!(fs::read_dir(root.join(".git"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|item| {
                item.file_name()
                    .to_string_lossy()
                    .starts_with("sdh-activation-retry-")
                    && fs::read(item.path().join(PROTOCOL_PATH))
                        .is_ok_and(|bytes| bytes == original.as_bytes())
            }));
    }
}
