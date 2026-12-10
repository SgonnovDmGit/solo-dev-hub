//! The source worktree is not an exchange ref. Install a local-only ignore
//! before any lane file is used, and refuse paths Git already tracks.
use crate::{git_ops, git_sync};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

const MAX_EXCLUDE: u64 = 1024 * 1024;

pub(super) struct SourceLane<'a> {
    git: &'a git_ops::GitBinary,
    root: &'a Path,
    slug: String,
    rel: String,
    exclude: PathBuf,
    index: PathBuf,
}

struct GitLock(PathBuf);

impl GitLock {
    fn at(path: &Path) -> Result<Self, String> {
        let mut lock = path.as_os_str().to_owned();
        lock.push(".lock");
        let lock = PathBuf::from(lock);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .map_err(|e| format!("remote REQ cannot lock local Git metadata; retry: {e}"))?;
        Ok(Self(lock))
    }
}

impl Drop for GitLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl<'a> SourceLane<'a> {
    pub(super) fn bind(
        git: &'a git_ops::GitBinary,
        root: &'a Path,
        slug: &str,
        dir: &Path,
    ) -> Result<Self, String> {
        for key in [
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_CONFIG",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_NAMESPACE",
        ] {
            if std::env::var_os(key).is_some() {
                return Err(format!(
                    "remote REQ cannot use a source checkout with {key} overridden"
                ));
            }
        }
        let rel = relative_lane(root, dir)?;
        let origin = git_sync::origin_url_of_worktree_root(git, root)?;
        if !git_ops::remote_matches_github(&origin, slug) {
            return Err("remote REQ ignore requires the registered writer origin".into());
        }
        let dot_git = root.join(".git");
        let dot_git_is_dir = require_git_control_file(&dot_git)?;
        let out = git_sync::run_ok(
            git,
            root,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--absolute-git-dir",
                "--git-common-dir",
                "--git-path",
                "info/exclude",
                "--git-path",
                "index",
            ],
        )?;
        let text = std::str::from_utf8(&out.stdout).map_err(|_| "invalid Git metadata path")?;
        let paths: Vec<_> = text.lines().map(PathBuf::from).collect();
        let [git_dir, common, exclude, index] = paths.as_slice() else {
            return Err("ambiguous remote REQ Git metadata paths".into());
        };
        if !paths.iter().all(|p| p.is_absolute())
            || exclude != &common.join("info").join("exclude")
            || index != &git_dir.join("index")
        {
            return Err("remote REQ Git metadata resolves outside its bound worktree".into());
        }
        let git_dir = fs::canonicalize(git_dir).map_err(io_error)?;
        let common = fs::canonicalize(common).map_err(io_error)?;
        if git_dir == common {
            // A .git pointer alone can make a directory appear to be a
            // second checkout while pointing at somebody else's index.
            if !dot_git_is_dir || fs::canonicalize(&dot_git).map_err(io_error)? != git_dir {
                return Err("remote REQ checkout has no independently bound Git index".into());
            }
        } else {
            // Linked worktrees share info/exclude but have a separate index.
            // Require Git's per-worktree metadata and backlink to this root.
            let worktrees = child_dir(&common, "worktrees")?;
            if dot_git_is_dir || git_dir.parent() != Some(worktrees.as_path()) {
                return Err(
                    "remote REQ worktree metadata is not in its Git common directory".into(),
                );
            }
            let backlink = read_regular(&git_dir.join("gitdir"))?
                .ok_or("remote REQ worktree is missing its Git backlink")?;
            let backlink =
                std::str::from_utf8(&backlink).map_err(|_| "invalid Git worktree backlink")?;
            let backlink = Path::new(backlink.trim_end_matches(['\r', '\n']));
            let backlink = if backlink.is_absolute() {
                backlink.to_owned()
            } else {
                git_dir.join(backlink)
            };
            if fs::canonicalize(backlink).map_err(io_error)?
                != fs::canonicalize(dot_git).map_err(io_error)?
            {
                return Err(
                    "remote REQ Git worktree backlink points to a different checkout".into(),
                );
            }
        }
        let info = common.join("info");
        match fs::symlink_metadata(&info) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(&info) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(io_error(e)),
            },
            Err(e) => return Err(io_error(e)),
            Ok(_) => {}
        }
        let info = child_dir(&common, "info")?;
        Ok(Self {
            git,
            root,
            slug: slug.to_owned(),
            rel,
            exclude: info.join("exclude"),
            index: git_dir.join("index"),
        })
    }

    /// Mutate only ignored, untracked data. Hold the checkout's actual index
    /// lock briefly across the file effect (never across network operations).
    pub(super) fn with_clean_index<T>(
        &self,
        f: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let _index = GitLock::at(&self.index)?;
        self.check()?;
        f()
    }

    pub(super) fn install<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let _index = GitLock::at(&self.index)?;
        self.no_nested_repo()?;
        self.untracked()?;
        let _exclude = GitLock::at(&self.exclude)?;
        let before = read_regular(&self.exclude)?;
        let line = format!("/{}/", self.rel);
        let bytes = before.as_deref().unwrap_or_default();
        if !bytes
            .split(|b| *b == b'\n')
            .any(|old| old.strip_suffix(b"\r").unwrap_or(old) == line.as_bytes())
        {
            let mut updated = bytes.to_vec();
            if !updated.is_empty() && !updated.ends_with(b"\n") {
                updated.push(b'\n');
            }
            updated.extend_from_slice(line.as_bytes());
            updated.push(b'\n');
            if updated.len() as u64 > MAX_EXCLUDE {
                return Err("remote REQ Git info/exclude exceeds size limit".into());
            }
            let mut next = tempfile::NamedTempFile::new_in(self.exclude.parent().unwrap())
                .map_err(io_error)?;
            if before.is_some() {
                next.as_file()
                    .set_permissions(
                        fs::symlink_metadata(&self.exclude)
                            .map_err(io_error)?
                            .permissions(),
                    )
                    .map_err(io_error)?;
            }
            next.write_all(&updated)
                .and_then(|_| next.as_file().sync_all())
                .map_err(io_error)?;
            if read_regular(&self.exclude)? != before {
                return Err("Git info/exclude changed during remote REQ setup; retry".into());
            }
            if before.is_some() {
                next.persist(&self.exclude).map_err(|e| io_error(e.error))?;
            } else {
                next.persist_noclobber(&self.exclude)
                    .map_err(|e| io_error(e.error))?;
            }
        }
        self.ignored()?;
        f()
    }

    pub(super) fn check(&self) -> Result<(), String> {
        let current = Self::bind(self.git, self.root, &self.slug, &self.root.join(&self.rel))?;
        if current.index != self.index || current.exclude != self.exclude {
            return Err("remote REQ writer worktree or common Git directory changed; retry".into());
        }
        self.no_nested_repo()?;
        self.untracked()?;
        self.ignored()
    }

    fn no_nested_repo(&self) -> Result<(), String> {
        let mut p = self.root.to_path_buf();
        for part in self.rel.split('/') {
            p.push(part);
            match fs::symlink_metadata(p.join(".git")) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(e)),
                Ok(_) => return Err("remote REQ lane crosses a nested Git checkout".into()),
            }
        }
        Ok(())
    }

    fn ignored(&self) -> Result<(), String> {
        let pattern = format!("/{}/", self.rel);
        let current = read_regular(&self.exclude)?.unwrap_or_default();
        if !current
            .split(|b| *b == b'\n')
            .any(|line| line.strip_suffix(b"\r").unwrap_or(line) == pattern.as_bytes())
            || !git_ops::check_ignore(
                self.git,
                self.root,
                Path::new(&format!("{}/", self.rel)),
                true,
            )?
        {
            return Err(
                "Git ignore does not protect the exact remote REQ lane (check for an override)"
                    .into(),
            );
        }
        Ok(())
    }

    fn untracked(&self) -> Result<(), String> {
        // Use exact pathspecs (plus icase to guard Windows-equivalent paths).
        // Index entries cover clean tracked paths and all staging modes.
        // A staged deletion can leave a path only in HEAD; refuse that too.
        match fs::symlink_metadata(&self.index) {
            Ok(md) if md.is_file() && !md.file_type().is_symlink() => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(e)),
            Ok(_) => return Err("remote REQ worktree index is not a regular file".into()),
        }
        let spec = format!(":(top,literal,icase){}", self.rel);
        for args in [
            vec!["ls-files", "--cached", "-z", "--", &spec],
            vec![
                "diff",
                "--cached",
                "--name-only",
                "--no-renames",
                "--no-ext-diff",
                "-z",
                "--",
                &spec,
            ],
        ] {
            if !git_sync::run_ok(self.git, self.root, &args)?
                .stdout
                .is_empty()
            {
                return Err("remote REQ lane contains tracked or staged source files; leave them untouched and remove them from the source index before retrying".into());
            }
        }
        Ok(())
    }
}

fn relative_lane(root: &Path, dir: &Path) -> Result<String, String> {
    let parts: Vec<_> = dir
        .strip_prefix(root)
        .map_err(|_| "remote REQ lane is outside its checkout")?
        .components()
        .collect();
    match parts.as_slice() {
        [Component::Normal(docs), Component::Normal(remote), Component::Normal(side), Component::Normal(key)]
            if *docs == "docs"
                && *remote == "remote-req"
                && (*side == "outbox" || *side == "inbox")
                && key.to_str().is_some_and(|k| {
                    k.len() == 64
                        && k.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                }) =>
        {
            Ok(format!(
                "docs/remote-req/{}/{}",
                side.to_str().unwrap(),
                key.to_str().unwrap()
            ))
        }
        _ => Err("not an exact generated remote REQ lane path".into()),
    }
}

fn require_git_control_file(path: &Path) -> Result<bool, String> {
    let md = fs::symlink_metadata(path).map_err(io_error)?;
    if md.file_type().is_symlink() || !(md.is_dir() || md.is_file()) {
        return Err("remote REQ checkout has an unsafe .git entry".into());
    }
    Ok(md.is_dir())
}

fn child_dir(parent: &Path, name: &str) -> Result<PathBuf, String> {
    let child = parent.join(name);
    let md = fs::symlink_metadata(&child).map_err(io_error)?;
    if !md.is_dir()
        || md.file_type().is_symlink()
        || fs::canonicalize(&child).map_err(io_error)? != child
    {
        return Err("remote REQ Git metadata directory crosses a link".into());
    }
    Ok(child)
}

fn read_regular(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let md = match fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(e)),
    };
    if !md.is_file() || md.file_type().is_symlink() || md.len() > MAX_EXCLUDE {
        return Err("remote REQ Git metadata is not a bounded regular file".into());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(io_error)?
        .take(MAX_EXCLUDE + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > MAX_EXCLUDE {
        return Err("remote REQ Git metadata changed size while reading".into());
    }
    Ok(Some(bytes))
}

fn io_error(e: io::Error) -> String {
    format!("remote REQ local Git metadata: {e}")
}
