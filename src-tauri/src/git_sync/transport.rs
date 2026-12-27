//! Move a sync recipient to a previously planned commit. A checked-out ref
//! and its checkout must move together; raw ref CAS is for unoccupied refs.

use super::{
    failure, refuse_protected, rev_parse, run_git, run_ok, same_branch, stdout_text,
    update_ref_cas, validate_branch, RunOpts,
};
use crate::git_ops::{current_branch, GitBinary};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::{fs, io};

pub(crate) fn checkout(
    git: &GitBinary,
    root: &Path,
    branch: &str,
) -> Result<Option<PathBuf>, String> {
    let out = run_ok(git, root, &["worktree", "list", "--porcelain", "-z"])?;
    let listing = std::str::from_utf8(&out.stdout).map_err(|e| e.to_string())?;
    let mut found = None;
    for record in listing.split("\0\0") {
        let mut fields = record.split('\0');
        let Some(path) = fields.next().and_then(|f| f.strip_prefix("worktree ")) else {
            if record.is_empty() {
                continue;
            }
            return Err("unrecognized worktree record".into());
        };
        // During rebase/bisect HEAD can be detached although Git still
        // reserves the original branch for that worktree. A deleted worktree
        // has no operation to finish, and Git cannot even start in it.
        let flag = |name| fields.clone().any(|f| f.split(' ').next() == Some(name));
        if flag("detached") && !flag("prunable") {
            let dir = git_path(git, Path::new(path), "--absolute-git-dir")?;
            for name in [
                "rebase-merge/head-name",
                "rebase-apply/head-name",
                "BISECT_START",
            ] {
                match fs::read_to_string(dir.join(name)) {
                    Ok(b) if same_branch(b.trim_end(), branch) => {
                        return Err(format!("{branch}: {path}: operation in progress: {name}"));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("{path}: {name}: {e}")),
                }
            }
        }
        if !fields
            .clone()
            .filter_map(|f| f.strip_prefix("branch refs/heads/"))
            .any(|b| same_branch(b, branch))
        {
            continue;
        }
        if let Some(reason) = fields
            .filter(|s| !s.is_empty())
            .find(|s| matches!(s.split(' ').next(), Some("locked" | "prunable")))
        {
            return Err(format!("{branch}: {path}: {reason}"));
        }
        if found.replace(PathBuf::from(path)).is_some() {
            return Err(format!("{branch}: checked out in multiple worktrees"));
        }
    }
    Ok(found)
}

pub(crate) fn git_path(git: &GitBinary, root: &Path, flag: &str) -> Result<PathBuf, String> {
    let out = run_ok(git, root, &["rev-parse", "--path-format=absolute", flag])?;
    let path = std::str::from_utf8(&out.stdout)
        .map_err(|e| e.to_string())?
        .strip_suffix('\n')
        .ok_or("missing git path")?;
    Path::new(path)
        .canonicalize()
        .map_err(|e| format!("{path}: {e}"))
}

fn verify_linked_binding(git: &GitBinary, root: &Path, wt: &Path) -> Result<(), String> {
    let path = wt.canonicalize().map_err(|e| e.to_string())?;
    if path == root.canonicalize().map_err(|e| e.to_string())?
        || git_path(git, wt, "--show-toplevel")? != path
        || git_path(git, wt, "--git-common-dir")? != git_path(git, root, "--git-common-dir")?
    {
        return Err("checkout binding changed".into());
    }
    let dir = git_path(git, wt, "--absolute-git-dir")?;
    for name in [
        "index.lock",
        "MERGE_HEAD",
        "rebase-merge",
        "rebase-apply",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "sequencer",
        "BISECT_START",
    ] {
        if dir.join(name).try_exists().map_err(|e| e.to_string())? {
            return Err(format!("operation in progress: {name}"));
        }
    }
    Ok(())
}

fn ready_for_update(git: &GitBinary, root: &Path, wt: &Path) -> Result<(), String> {
    verify_linked_binding(git, root, wt)?;
    let status = run_ok(
        git,
        wt,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    )?;
    if !status.stdout.is_empty() {
        return Err("worktree or index has local changes".into());
    }
    Ok(())
}

/// Activation already isolated its verified obstructions. Run the same
/// non-overwriting FF as the current-checkout path, bound to this checkout.
pub(crate) fn install_activation_at(
    git: &GitBinary,
    root: &Path,
    wt: &Path,
    branch: &str,
    old: &str,
    new: &str,
) -> Result<bool, String> {
    refuse_protected(branch)?;
    validate_branch(branch)?;
    let Some(bound) = checkout(git, root, branch)? else {
        return Ok(false);
    };
    let path = wt.canonicalize().map_err(|e| e.to_string())?;
    if bound.canonicalize().map_err(|e| e.to_string())? != path {
        return Ok(false);
    }
    if path != root.canonicalize().map_err(|e| e.to_string())? {
        verify_linked_binding(git, root, wt)?;
    }
    install_current(git, wt, branch, old, new)
}

/// Both ids belong to the caller's snapshot. `new` is either the verified
/// remote descendant, or a commit built with `old` as its parent.
pub(crate) fn advance(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    old: Option<&str>,
    new: &str,
) -> Result<bool, String> {
    refuse_protected(branch)?;
    validate_branch(branch)?;
    let Some(wt) = checkout(git, root, branch)? else {
        return update_ref_cas(git, root, &format!("refs/heads/{branch}"), new, old);
    };
    let apply = || -> Result<bool, String> {
        ready_for_update(git, root, &wt)?;
        if old.is_none()
            || rev_parse(git, &wt, "HEAD")?.as_deref() != old
            || current_branch(git, &wt)?.as_deref() != Some(branch)
            || checkout(git, root, branch)?.as_deref() != Some(wt.as_path())
        {
            return Ok(false);
        }
        run_ok(
            git,
            &wt,
            &[
                "merge",
                "--ff-only",
                "--no-autostash",
                "--no-squash",
                "--no-overwrite-ignore",
                new,
            ],
        )?;
        if rev_parse(git, &wt, "HEAD")?.as_deref() != Some(new) {
            return Ok(false);
        }
        Ok(true)
    };
    apply().map_err(|e| format!("{branch}: {}: {e}", wt.display()))
}

pub(crate) enum Candidate {
    Merged(String),
    Conflict {
        files: Vec<String>,
        worktree: Option<PathBuf>,
    },
}

/// Prepare a local transport join using the exact, already proved published
/// tree. Both histories remain reachable in the checkout.
pub(crate) fn join_published_tree(
    git: &GitBinary,
    root: &Path,
    local: &str,
    published: &str,
    message: &str,
    name: &str,
    email: &str,
) -> Result<String, String> {
    super::validate_rev(local)?;
    super::validate_rev(published)?;
    commit_merge_tree(
        git,
        root,
        &format!("{published}^{{tree}}"),
        (local, published),
        message,
        (name, email),
    )
}

/// Keep the entire private local tree, applying only the caller's verified
/// journal replacements before recording the published second parent.
pub(crate) fn join_local_with_clocks(
    git: &GitBinary,
    root: &Path,
    local: &str,
    published: &str,
    message: &str,
    author: (&str, &str),
    changes: &[super::FileChange],
) -> Result<String, String> {
    super::validate_rev(local)?;
    super::validate_rev(published)?;
    let tree = super::tree_with_changes(git, root, local, changes)?;
    commit_merge_tree(git, root, &tree, (local, published), message, author)
}

fn commit_merge_tree(
    git: &GitBinary,
    root: &Path,
    tree: &str,
    (local, remote): (&str, &str),
    message: &str,
    (name, email): (&str, &str),
) -> Result<String, String> {
    let commit = run_ok(
        git,
        root,
        &[
            "-c",
            &format!("user.name={name}"),
            "-c",
            &format!("user.email={email}"),
            "commit-tree",
            tree,
            "-p",
            local,
            "-p",
            remote,
            "-m",
            message,
        ],
    )?;
    Ok(stdout_text(&commit))
}

/// A planned commit is built on an exact tip. Git installs it in
/// the selected checkout without staging, stashing, or copying user files.
pub(crate) fn install_planned(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    old: &str,
    new: &str,
) -> Result<bool, String> {
    refuse_protected(dev)?;
    validate_branch(dev)?;
    if current_branch(git, root)?.as_deref() != Some(dev) {
        return advance(git, root, dev, Some(old), new);
    }
    install_current(git, root, dev, old, new)
}

pub(crate) fn install_current(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    old: &str,
    new: &str,
) -> Result<bool, String> {
    install_current_inner(git, root, dev, old, new, false)
}

/// Used only after proof of an old-tree -> compact adoption on Windows.
/// Never change persistent Git configuration.
pub(crate) fn install_current_old_tree(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    old: &str,
    new: &str,
) -> Result<bool, String> {
    install_current_inner(git, root, dev, old, new, cfg!(windows))
}

/// Git for Windows can leave a new clone with HEAD but *no* index when
/// checkout hits an old chunked ledger path. Prove exactly this shape using
/// an isolated index populated from the pinned old tree. An existing index
/// is never rebuilt here, even if it would be convenient.
#[cfg(windows)]
fn finish_incomplete_old_clone(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    old: &str,
    new: &str,
) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    let out = run_ok(
        git,
        root,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?;
    let index = PathBuf::from(stdout_text(&out));
    if index.try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    let confirm = || -> Result<(), String> {
        let dir = git_path(git, root, "--absolute-git-dir")?;
        for name in [
            "index.lock",
            "MERGE_HEAD",
            "rebase-merge",
            "rebase-apply",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "sequencer",
            "BISECT_START",
        ] {
            if dir.join(name).try_exists().map_err(|e| e.to_string())? {
                return Err(format!(
                    "incomplete checkout has an operation in progress: {name}"
                ));
            }
        }
        if index.try_exists().map_err(|e| e.to_string())?
            || rev_parse(git, root, "HEAD")?.as_deref() != Some(old)
            || current_branch(git, root)?.as_deref() != Some(branch)
        {
            return Err("incomplete checkout changed while checking old paths".into());
        }
        Ok(())
    };
    confirm()?;
    let scratch = super::TempIndex(super::temp_index_path(git, root)?);
    let env = [("GIT_INDEX_FILE", scratch.0.as_os_str())];
    let opts = RunOpts {
        env: &env,
        ..RunOpts::LOCAL
    };
    super::run_ok_with(git, root, &["read-tree", old], &opts)?;
    let missing = || -> Result<Vec<u8>, String> {
        let out = super::run_ok_with(
            git,
            root,
            &[
                "--no-optional-locks",
                "-c",
                "core.longpaths=true",
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--untracked-files=no",
                "--ignore-submodules=none",
            ],
            &opts,
        )?;
        let mut paths = Vec::new();
        for change in out.stdout.split(|b| *b == 0).filter(|b| !b.is_empty()) {
            let path = change.strip_prefix(b" D ").ok_or(
                "incomplete checkout contains modified tracked bytes; leave them untouched",
            )?;
            paths.extend_from_slice(path);
            paths.push(0);
        }
        Ok(paths)
    };
    let paths = missing()?;
    let removed = run_ok(
        git,
        root,
        &[
            "--literal-pathspecs",
            "diff",
            "--name-only",
            "--diff-filter=D",
            "--no-renames",
            "-z",
            old,
            new,
            "--",
            ".sdh/edit-clocks/v2",
        ],
    )?;
    let retired: std::collections::BTreeSet<_> = removed.stdout.split(|b| *b == 0).collect();
    if !paths.split(|b| *b == 0).any(|path| {
        retired.contains(path)
            && std::str::from_utf8(path)
                .is_ok_and(|path| root.join(path).as_os_str().encode_wide().count() >= 260)
    }) {
        return Err("missing index is not an incomplete checkout of a retired long journal".into());
    }
    confirm()?;
    // Without --force, even bytes appearing between proof and checkout are
    // never overwritten. Other untracked paths never enter this list.
    super::run_ok_with(
        git,
        root,
        &[
            "-c",
            "core.longpaths=true",
            "checkout-index",
            "-z",
            "--stdin",
        ],
        &RunOpts {
            stdin: Some(&paths),
            ..opts
        },
    )?;
    if !missing()?.is_empty() {
        return Err("old checkout did not materialize the proved tracked paths".into());
    }
    confirm()?;
    // A create-new link makes the proved index available without replacing
    // a concurrently created index. The temporary name falls away on drop.
    fs::hard_link(&scratch.0, &index).map_err(|e| format!("install proved old index: {e}"))
}

fn install_current_inner(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    old: &str,
    new: &str,
    long_paths: bool,
) -> Result<bool, String> {
    refuse_protected(dev)?;
    if super::repo_state(git, root)? != super::RepoState::Clean
        || rev_parse(git, root, "HEAD")?.as_deref() != Some(old)
        || current_branch(git, root)?.as_deref() != Some(dev)
    {
        return Ok(false);
    }
    #[cfg(windows)]
    if long_paths {
        // Reconstructing an incomplete checkout writes tracked paths and its
        // index. Refuse protected refs and prove the pinned fast-forward first.
        if !super::is_ancestor(git, root, old, new)? {
            return Ok(false);
        }
        finish_incomplete_old_clone(git, root, dev, old, new)?;
    }
    let mut args = Vec::new();
    if long_paths {
        args.extend(["-c", "core.longpaths=true"]);
    }
    args.extend([
        "merge",
        "--ff-only",
        "--no-autostash",
        "--no-squash",
        "--no-overwrite-ignore",
        new,
    ]);
    run_ok(git, root, &args)?;
    Ok(rev_parse(git, root, &format!("refs/heads/{dev}"))?.as_deref() == Some(new))
}

/// Run ort without writing a user's index or files. The SDH driver consults
/// HEAD for history, so even an unoccupied ref needs its own checkout context.
pub(crate) fn merge_candidate(
    git: &GitBinary,
    root: &Path,
    branch: &str,
    local: &str,
    remote: &str,
    message: &str,
    name: &str,
    email: &str,
    corrections: &[super::FileChange],
    whole_file_resolutions: &std::collections::BTreeSet<String>,
) -> Result<Candidate, String> {
    refuse_protected(branch)?;
    validate_branch(branch)?;
    let linked = checkout(git, root, branch)?;
    let scratch = std::env::temp_dir().join(format!("sdh-merge-{}", uuid::Uuid::new_v4()));
    let wt = linked.as_deref().unwrap_or(&scratch);
    if linked.is_some() {
        // merge-tree only reads this checkout. For a linked worktree, keep
        // the existing binding/cleanliness checks before any planned move.
        if wt.canonicalize().map_err(|e| e.to_string())?
            != root.canonicalize().map_err(|e| e.to_string())?
        {
            ready_for_update(git, root, wt).map_err(|e| format!("{}: {e}", wt.display()))?;
        }
        if current_branch(git, wt)?.as_deref() != Some(branch) {
            return Err(format!("{branch}: checkout changed; retry after fetch"));
        }
    } else {
        run_ok(
            git,
            root,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                wt.as_os_str(),
                OsStr::new(local),
            ],
        )?;
    }
    let result = (|| {
        if rev_parse(git, wt, "HEAD")?.as_deref() != Some(local) {
            return Err(format!("{branch}: local tip changed; retry after fetch"));
        }
        // Unlike `git merge`, merge-tree doesn't export GITHEAD_<oid> for
        // external drivers. Give the history-aware SDH driver the pinned input.
        let key = format!("GITHEAD_{remote}");
        let env = [(key.as_str(), OsStr::new(remote))];
        let opts = RunOpts {
            env: &env,
            ..RunOpts::LOCAL
        };
        let mut args = Vec::new();
        if !whole_file_resolutions.is_empty() {
            // The register addresses are paths. Ort must not carry the
            // losing bytes across a rename into a different register.
            args.extend(["-c", "merge.renames=false"]);
        }
        args.extend([
            "merge-tree",
            "--write-tree",
            "-z",
            "--name-only",
            "--messages",
            local,
            remote,
        ]);
        let out = run_git(git, wt, &args, &opts).map_err(|e| e.to_string())?;
        let mut fields = out.stdout.split(|b| *b == 0);
        // An external driver can print lines before ort writes its first NUL
        // record (the tree id). Do not parse those messages as conflict paths.
        let header = fields.next().unwrap_or_default();
        let tree = std::str::from_utf8(header.rsplit(|b| *b == b'\n').next().unwrap_or_default())
            .unwrap_or("");
        if !matches!(out.status.code(), Some(0 | 1)) {
            return Err(failure("merge-tree", &out));
        }
        if tree.len() != local.len() || !tree.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err("merge-tree returned no valid result tree".into());
        }
        if out.status.code() == Some(1) {
            let files: Vec<_> = fields
                .take_while(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            if files.is_empty() {
                return Err(failure("merge-tree", &out));
            }
            if files
                .iter()
                .any(|path| !whole_file_resolutions.contains(path))
            {
                return Ok(Candidate::Conflict {
                    files,
                    worktree: linked.clone(),
                });
            }
        }
        let corrected;
        let tree = if corrections.is_empty() {
            tree
        } else {
            corrected = super::tree_with_changes(git, wt, tree, corrections)?;
            &corrected
        };
        commit_merge_tree(git, wt, tree, (local, remote), message, (name, email))
            .map(Candidate::Merged)
    })();
    if linked.is_none() {
        // Never force removal. If a hook or another process dirtied the scratch
        // checkout, leave it intact and do not install the candidate.
        run_ok(
            git,
            root,
            &[OsStr::new("worktree"), OsStr::new("remove"), wt.as_os_str()],
        )
        .map_err(|e| format!("{}: {e}", wt.display()))?;
    }
    result
}
