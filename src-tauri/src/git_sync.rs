// F-000044 / T-000217: git layer for contributor mode.
//
// Two installs of the app (owner = "main", helper = "contributor") share repos
// through git. This module is the git plumbing only: fetch / fast-forward /
// commit into a branch that is NOT checked out / push. No sync logic, no DB,
// no UI — the orchestration (T-000218, T-000220) calls these functions.
//
// Safety rules enforced here, before any git process is spawned:
//   * `master` / `main` are never written to, never pushed (`is_protected_branch`).
//   * no `--force`, `-f` or `+refspec` is ever passed to git.
//   * network commands run non-interactively (`GIT_TERMINAL_PROMPT=0`) and
//     under a timeout, so a credential prompt can never freeze the app.
//   * the working tree, the real index, HEAD and the current branch are never
//     touched by `commit_files_to_branch` (temp index + plumbing).

// Consumed by the contributor-mode tasks that follow (T-000218, T-000220).
#![allow(dead_code)]

pub(crate) mod github;
pub(crate) mod transport;

use crate::git_memo;
use crate::git_ops::{self, GitBinary, RepoState};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Default timeout for network commands (fetch / push).
pub const NET_TIMEOUT: Duration = Duration::from_secs(60);
/// Bounded budget for the lightweight revocation-path observation. The
/// advertisement transfers no objects and the single-ref fetch is small,
/// so even two worst-case attempts leave the pending exchange cleanup a
/// fresh, bounded opportunity inside the same fresh-evidence ticket
/// instead of starving it on every retry.
pub(crate) const REVOCATION_OBSERVE_TIMEOUT: Duration = Duration::from_secs(15);
/// Bounded wait for a revocation control push. The write carries a few
/// hundred bytes; a push that outlives this budget is a degraded network
/// to retry on the next pass, not a reason to starve the pending exchange
/// cleanup inside the same fresh-evidence ticket.
pub(crate) const REVOCATION_PUSH_TIMEOUT: Duration = Duration::from_secs(25);
/// Timeout for local commands. Local git ops finish in milliseconds; this only
/// guards against a wedged process (e.g. a hook waiting on input).
const LOCAL_TIMEOUT: Duration = Duration::from_secs(120);
/// How long to wait for the output pipes to drain after the process exited.
const DRAIN_GRACE: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetErrorKind {
    Auth,
    Network,
    Timeout,
    Other,
}

/// Failure of a network git command. `message` never carries credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetError {
    pub kind: NetErrorKind,
    pub message: String,
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FfOutcome {
    UpToDate,
    FastForwarded,
    LocalAhead,
    Diverged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    UpToDate,
    Merged,
    Conflict { files: Vec<String> },
}

/// The payload of a [`FileChange`].
///
/// `Bytes` is stored through `hash-object -w --stdin --path=<rel>`, i.e. the
/// path's clean/EOL filters apply exactly like `git add` — correct for
/// worktree-sourced bytes. `Blob` reuses an existing object id verbatim: the
/// right shape when the published content IS a blob already (a detached
/// commit republishing tree content would otherwise run the clean filters a
/// second time — T-000257). `mode` is the source tree entry's mode, carried
/// through verbatim so executables and symlinks keep `100755`/`120000`
/// instead of collapsing to `100644`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileContent {
    Bytes(Vec<u8>),
    Blob { sha: String, mode: String },
}

/// One file to write into a branch. `content: None` deletes the file.
#[derive(Debug, Clone)]
pub struct FileChange {
    pub rel_path: PathBuf,
    pub content: Option<FileContent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchCommit {
    Committed {
        sha: String,
    },
    NothingToCommit,
    /// The branch ref moved between reading it and updating it. Nothing was
    /// written; the caller retries on the next sync.
    RefMoved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    Pushed,
    UpToDate,
    RejectedNonFastForward,
    /// The remote refused because the branch is protected (GH006 / GH013).
    RejectedProtected(String),
    RejectedOther(String),
}

// ---------------------------------------------------------------------------
// Safety helpers
// ---------------------------------------------------------------------------

/// `refs/heads/` prefix stripped, ASCII case-insensitively (NTFS and macOS
/// resolve `refs/heads/Master` to the `master` ref file).
fn short_branch(name: &str) -> &str {
    const PREFIX: &str = "refs/heads/";
    match name.get(..PREFIX.len()) {
        Some(p) if p.eq_ignore_ascii_case(PREFIX) => &name[PREFIX.len()..],
        _ => name,
    }
}

/// Branch names are compared ASCII case-insensitively everywhere in this
/// module: on case-insensitive filesystems `Dev` and `dev` are the same ref.
fn same_branch(a: &str, b: &str) -> bool {
    short_branch(a).eq_ignore_ascii_case(short_branch(b))
}

/// True for `master` and `main`, bare or as `refs/heads/<name>`, in any ASCII
/// letter case (`Master`, `MAIN`, ...).
pub fn is_protected_branch(name: &str) -> bool {
    let short = short_branch(name);
    short.eq_ignore_ascii_case("master") || short.eq_ignore_ascii_case("main")
}

fn refuse_protected(name: &str) -> Result<(), String> {
    if is_protected_branch(name) {
        Err(format!(
            "refusing to touch protected branch '{}'",
            short_branch(name)
        ))
    } else {
        Ok(())
    }
}

/// Branch-name check matching `git check-ref-format --branch` for short
/// names. Review follow-up (F-000045): the previous check only looked at the
/// name as a whole, so `.hidden`, `dev/.hidden` and `bad.lock/branch` passed
/// — git rejects them, and after the clone they silently became an "absent
/// branch" that attached on the default branch. Every rule of git is now
/// applied per component:
/// * no component may begin with `.` or end with `.lock`;
/// * no `..`, no leading/trailing `/`, no `//`, no trailing `.`;
/// * no ASCII control char, whitespace or one of `~ ^ : ? * [ \`;
/// * no `@{`, not `@`, not `HEAD` (any case);
/// * only short names (never `refs/...`) and nothing that could be read as
///   an option or a refspec.
/// F-000045: also used by `clone_repo_to` to reject a garbage configured
/// branch *before* anything is cloned — malformed must stay a `CloneFailed`,
/// distinct from the ratified "valid but absent → stay on the default branch".
pub(crate) fn validate_branch(name: &str) -> Result<(), String> {
    let bad = name.is_empty()
        || name.starts_with('-')
        || name.starts_with('/')
        || name.starts_with("refs/")
        || name.ends_with('/')
        || name.ends_with('.')
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
        || name == "@"
        || name.eq_ignore_ascii_case("HEAD")
        || name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
        || name
            .split('/')
            .any(|part| part.starts_with('.') || part.ends_with(".lock"));
    if bad {
        Err(format!("invalid branch name '{}'", name))
    } else {
        Ok(())
    }
}

/// A rev / ref / sha argument must not be readable as an option.
fn validate_rev(rev: &str) -> Result<(), String> {
    if rev.is_empty() || rev.starts_with('-') || rev.contains('\0') || rev.contains('\n') {
        Err(format!("invalid revision '{}'", rev.replace('\n', " ")))
    } else {
        Ok(())
    }
}

/// Repo-relative path in git form (forward slashes). Rejects absolute paths,
/// `..` and anything inside `.git`.
fn git_path(path: &Path) -> Result<String, String> {
    let mut parts: Vec<&str> = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(s) => {
                let s = s
                    .to_str()
                    .ok_or_else(|| format!("path is not valid UTF-8: {}", path.display()))?;
                if s.eq_ignore_ascii_case(".git") {
                    return Err(format!(
                        "path inside .git is not allowed: {}",
                        path.display()
                    ));
                }
                parts.push(s);
            }
            Component::CurDir => {}
            _ => return Err(format!("path must be repo-relative: {}", path.display())),
        }
    }
    if parts.is_empty() {
        return Err("empty path".to_string());
    }
    Ok(parts.join("/"))
}

/// Strip `scheme://user:token@` userinfo from every URL in `s`.
fn redact_credentials(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c == '/' || c.is_whitespace() || c == '\'' || c == '"')
            .unwrap_or(tail.len());
        let authority = &tail[..end];
        match authority.rfind('@') {
            Some(at) => out.push_str(&authority[at + 1..]),
            None => out.push_str(authority),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// Process runner
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum RunError {
    Spawn(String),
    Timeout { cmd: String, after: Duration },
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunError::Spawn(m) => write!(f, "{}", m),
            RunError::Timeout { cmd, after } => {
                write!(f, "git {} timed out after {}s", cmd, after.as_secs_f32())
            }
        }
    }
}

struct RunOpts<'a> {
    env: &'a [(&'a str, &'a OsStr)],
    stdin: Option<&'a [u8]>,
    timeout: Duration,
}

impl RunOpts<'_> {
    const LOCAL: RunOpts<'static> = RunOpts {
        env: &[],
        stdin: None,
        timeout: LOCAL_TIMEOUT,
    };
}

fn drain<R: Read + Send + 'static>(reader: Option<R>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    match reader {
        Some(mut r) => {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = r.read_to_end(&mut buf);
                let _ = tx.send(buf);
            });
        }
        None => {
            let _ = tx.send(Vec::new());
        }
    }
    rx
}

/// The git subcommand of `args`, skipping leading `-c <k=v>` pairs and options
/// (used only for messages).
fn subcommand<S: AsRef<OsStr>>(args: &[S]) -> String {
    let mut it = args
        .iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned());
    while let Some(a) = it.next() {
        if a == "-c" {
            it.next();
        } else if !a.starts_with('-') {
            return a;
        }
    }
    String::new()
}

/// Kill `child` and everything it spawned. `git.exe` on Windows is a launcher:
/// killing only that process leaves the real git and `git-remote-https` alive
/// and holding our pipes. `taskkill /T` walks the tree (no extra crate needed);
/// elsewhere the child leads its own process group, which `kill` takes down.
fn kill_process_tree(child: &mut Child) {
    let pid = child.id().to_string();
    #[cfg(windows)]
    {
        let _ = git_ops::spawn_cmd("taskkill")
            .args(["/T", "/F", "/PID", pid.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let group = format!("-{}", pid);
        let _ = git_ops::spawn_cmd("kill")
            .args(["-KILL", "--", group.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Run git with a timeout. Output is drained on helper threads so a large
/// stdout/stderr cannot deadlock the pipe; on timeout the whole process tree
/// is killed (see `kill_process_tree`), which also releases the pipes.
fn run_git<S: AsRef<OsStr>>(
    git: &GitBinary,
    repo: &Path,
    args: &[S],
    opts: &RunOpts,
) -> Result<Output, RunError> {
    let fixed = (opts.env.is_empty() && opts.stdin.is_none())
        .then(|| git_memo::key(&git.0, repo, args))
        .flatten();
    if let Some(stdout) = fixed.as_deref().and_then(git_memo::recall) {
        return Ok(Output {
            status: Default::default(),
            stdout,
            stderr: Vec::new(),
        });
    }
    let out = run_git_with_spawn(git, repo, args, opts, None, None)?;
    if let Some(key) = fixed.filter(|_| out.status.success()) {
        git_memo::keep(key, &out.stdout);
    }
    Ok(out)
}

pub(crate) type PushSpawn<'a> = dyn FnMut(&mut Command) -> Result<Child, String> + 'a;

fn run_git_with_spawn<S: AsRef<OsStr>>(
    git: &GitBinary,
    repo: &Path,
    args: &[S],
    opts: &RunOpts,
    at_spawn: Option<&mut PushSpawn<'_>>,
    deadline: Option<Instant>,
) -> Result<Output, RunError> {
    let label = subcommand(args);
    // Relative paths would be ambiguous for `GIT_INDEX_FILE` and `current_dir`.
    if !repo.is_absolute() {
        return Err(RunError::Spawn(format!(
            "git {}: repository path must be absolute: {}",
            label,
            repo.display()
        )));
    }
    let mut cmd = git_ops::spawn_cmd(&git.0);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.args(args)
        .current_dir(repo)
        // English messages: stderr is parsed to classify failures. LC_ALL would
        // override LC_MESSAGES, so it is removed for the child.
        .env_remove("LC_ALL")
        .env("LC_MESSAGES", "C")
        .env("LANGUAGE", "C")
        .stdin(if opts.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in opts.env {
        cmd.env(k, v);
    }
    if opts.timeout.is_zero() || deadline.is_some_and(|end| Instant::now() >= end) {
        return Err(RunError::Timeout {
            cmd: label,
            after: opts.timeout,
        });
    }
    let mut child = match at_spawn {
        Some(spawn) => spawn(&mut cmd).map_err(RunError::Spawn)?,
        None => cmd
            .spawn()
            .map_err(|e| RunError::Spawn(format!("git {} failed to start: {}", label, e)))?,
    };

    if let (Some(mut si), Some(data)) = (child.stdin.take(), opts.stdin) {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = si.write_all(&data);
            // `si` dropped here -> EOF for the child.
        });
    }
    let deadline = deadline.unwrap_or_else(|| Instant::now() + opts.timeout);
    wait_until(child, &label, deadline, opts.timeout)
}

/// Run a prepared local command that can start hooks or a signing prompt. It
/// gets no stdin, and is stopped with everything it spawned when `timeout` ends.
pub(crate) fn output_within(
    mut cmd: Command,
    label: &str,
    timeout: Duration,
) -> Result<Output, String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git {label} failed to start: {e}"))?;
    wait_until(child, label, Instant::now() + timeout, timeout).map_err(|e| e.to_string())
}

fn wait_until(
    mut child: Child,
    label: &str,
    deadline: Instant,
    timeout: Duration,
) -> Result<Output, RunError> {
    let label = label.to_owned();
    let out_rx = drain(child.stdout.take());
    let err_rx = drain(child.stderr.take());
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {}
            Err(e) => {
                kill_process_tree(&mut child);
                return Err(RunError::Spawn(format!("git {} wait failed: {}", label, e)));
            }
        }
        if Instant::now() >= deadline {
            kill_process_tree(&mut child);
            return Err(RunError::Timeout {
                cmd: label,
                after: timeout,
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let stdout = out_rx.recv_timeout(DRAIN_GRACE).unwrap_or_default();
    let stderr = err_rx.recv_timeout(DRAIN_GRACE).unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn stderr_text(out: &Output) -> String {
    redact_credentials(String::from_utf8_lossy(&out.stderr).trim())
}

fn stdout_text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn failure(sub: &str, out: &Output) -> String {
    format!(
        "git {} failed ({}): {}",
        sub,
        out.status
            .code()
            .map_or("signal".to_string(), |c| c.to_string()),
        stderr_text(out)
    )
}

/// Local command that must succeed.
pub(crate) fn run_ok<S: AsRef<OsStr>>(
    git: &GitBinary,
    repo: &Path,
    args: &[S],
) -> Result<Output, String> {
    run_ok_with(git, repo, args, &RunOpts::LOCAL)
}

fn run_ok_with<S: AsRef<OsStr>>(
    git: &GitBinary,
    repo: &Path,
    args: &[S],
    opts: &RunOpts,
) -> Result<Output, String> {
    let sub = subcommand(args);
    let out = run_git(git, repo, args, opts).map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(failure(&sub, &out))
    }
}

// ---------------------------------------------------------------------------
// Network: fetch
// ---------------------------------------------------------------------------

fn classify_net_stderr(stderr: &str) -> NetErrorKind {
    let s = stderr.to_ascii_lowercase();
    const AUTH: &[&str] = &[
        "authentication failed",
        "invalid username or password",
        "invalid username or token",
        "permission to ",
        "write access to repository not granted",
        "permission denied (publickey",
        "returned error: 401",
        "returned error: 403",
    ];
    // These indicate a missing credential at the client, not a remote denial.
    const CREDENTIAL_UNAVAILABLE: &[&str] = &[
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
    ];
    const NETWORK: &[&str] = &[
        "could not resolve host",
        "unable to access",
        "connection",
        "failed to connect",
        "network is unreachable",
        "does not appear to be a git repository",
        "could not read from remote repository",
        "does not exist",
        "no such file or directory",
        "operation timed out",
        "timed out",
    ];
    // GitHub also hides inaccessible private repos behind a 404. That
    // response alone proves neither a network failure nor bad credentials.
    if s.contains("repository not found") || s.contains("returned error: 404") {
        NetErrorKind::Other
    } else if AUTH
        .iter()
        .chain(CREDENTIAL_UNAVAILABLE)
        .any(|p| s.contains(p))
    {
        NetErrorKind::Auth
    } else if NETWORK.iter().any(|p| s.contains(p)) {
        NetErrorKind::Network
    } else {
        NetErrorKind::Other
    }
}

fn net_error_from_output(sub: &str, out: &Output) -> NetError {
    let text = stderr_text(out);
    let mut message = format!("git {} failed: {}", sub, text);
    if message.len() > 1000 {
        let mut cut = 1000;
        while !message.is_char_boundary(cut) {
            cut -= 1;
        }
        message.truncate(cut);
    }
    NetError {
        kind: classify_net_stderr(&text),
        message,
    }
}

fn net_error_from_run(e: RunError) -> NetError {
    match e {
        RunError::Timeout { .. } => NetError {
            kind: NetErrorKind::Timeout,
            message: e.to_string(),
        },
        RunError::Spawn(m) => NetError {
            kind: NetErrorKind::Other,
            message: redact_credentials(&m),
        },
    }
}

fn net_opts<'a>(env: &'a [(&'a str, &'a OsStr)], timeout: Duration) -> RunOpts<'a> {
    RunOpts {
        env,
        stdin: None,
        timeout,
    }
}

/// Non-interactive environment for every network command.
fn net_env() -> [(&'static str, &'static OsStr); 2] {
    [
        ("GIT_TERMINAL_PROMPT", OsStr::new("0")),
        // Git Credential Manager: fail instead of opening a prompt.
        ("GCM_INTERACTIVE", OsStr::new("never")),
    ]
}

/// A transfer slower than 1000 B/s for 30 s ends by itself, so a stalled HTTP
/// connection does not have to wait for the overall timeout.
const LOW_SPEED_ARGS: [&str; 4] = [
    "-c",
    "http.lowSpeedLimit=1000",
    "-c",
    "http.lowSpeedTime=30",
];

/// `git fetch <remote>` — non-interactive, 60 s timeout.
pub fn fetch(git: &GitBinary, repo: &Path, remote: &str) -> Result<(), NetError> {
    fetch_with_timeout(git, repo, remote, NET_TIMEOUT)
}

pub fn fetch_with_timeout(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    timeout: Duration,
) -> Result<(), NetError> {
    fetch_args(git, repo, remote, timeout, &[])
}

/// Shared sync needs the actual branch namespace, even in a single-branch
/// clone. Pruning also lets callers distinguish a deleted head from a tip
/// that simply has not moved.
pub(crate) fn fetch_shared_heads(git: &GitBinary, repo: &Path) -> Result<(), NetError> {
    fetch_shared_heads_observed(git, repo, |_| {})
}

/// Observe a single structural ref without using a user's checkout, local Git
/// config, or tracking refs. The caller validates the canonical GitHub name;
/// the returned commit is meaningful only in the supplied fresh bare repo.
pub(crate) fn fetch_structural_tip(
    git: &GitBinary,
    bare: &Path,
    url: &str,
    branch: &str,
) -> Result<String, String> {
    fetch_structural_tip_until(git, bare, url, branch, Instant::now() + NET_TIMEOUT)
}

pub(crate) fn fetch_structural_tip_until(
    git: &GitBinary,
    bare: &Path,
    url: &str,
    branch: &str,
    deadline: Instant,
) -> Result<String, String> {
    fetch_structural_ref(git, bare, url, branch, "--depth=1", deadline)
}

pub(crate) fn deepen_structural_tip(
    git: &GitBinary,
    bare: &Path,
    url: &str,
    branch: &str,
) -> Result<String, String> {
    deepen_structural_tip_until(git, bare, url, branch, Instant::now() + NET_TIMEOUT)
}

pub(crate) fn deepen_structural_tip_until(
    git: &GitBinary,
    bare: &Path,
    url: &str,
    branch: &str,
    deadline: Instant,
) -> Result<String, String> {
    fetch_structural_ref(git, bare, url, branch, "--deepen=128", deadline)
}

fn fetch_structural_ref(
    git: &GitBinary,
    bare: &Path,
    url: &str,
    branch: &str,
    depth: &str,
    deadline: Instant,
) -> Result<String, String> {
    validate_branch(branch)?;
    refuse_protected(branch)?;
    let local_opts = || net_opts(&[], deadline.saturating_duration_since(Instant::now()));
    if github::authenticated(git, "fetch").map_err(|e| e.to_string())? {
        let mut args = LOW_SPEED_ARGS.map(str::to_owned).to_vec();
        args.extend([
            "fetch".into(),
            "--no-tags".into(),
            depth.into(),
            "--no-recurse-submodules".into(),
            "origin".into(),
            format!("+refs/heads/{branch}:refs/sdh/structural-tip"),
        ]);
        let out = github::run_structural(git, bare, url, &args, None, deadline)
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(net_error_from_output("fetch structural ref", &out).to_string());
        }
        return github::scratch_command(
            git,
            bare,
            None,
            &["rev-parse", "--verify", "refs/sdh/structural-tip^{commit}"],
            None,
            deadline,
        )
        .map(|out| stdout_text(&out))
        .map_err(|e| e.to_string());
    }
    run_ok_with(git, bare, &["init", "--bare"], &local_opts())?;
    let expanded = run_ok_with(
        git,
        bare,
        &["ls-remote", "--get-url", "--", url],
        &local_opts(),
    )?;
    if stdout_text(&expanded) != url {
        return Err("Git rewrote the bound structural origin".into());
    }
    // This ref only records a new observation in a disposable bare store.
    // The caller must establish continuity against its accepted checkpoint;
    // shallow Git cannot always compare the two observations itself.
    let refspec = format!("+refs/heads/{branch}:refs/sdh/structural-tip");
    let policy = redirect_parameters(url);
    let env = redirect_env(&policy);
    let mut args: Vec<String> = LOW_SPEED_ARGS.iter().map(|a| a.to_string()).collect();
    for fixed in [
        "fetch".to_string(),
        "--no-tags".to_string(),
        depth.to_string(),
        "--no-recurse-submodules".to_string(),
        "--".to_string(),
        url.to_string(),
        refspec.clone(),
    ] {
        args.push(fixed);
    }
    let out = run_git(
        git,
        bare,
        &args,
        &net_opts(&env, deadline.saturating_duration_since(Instant::now())),
    )
    .map_err(|e| net_error_from_run(e).to_string())?;
    if !out.status.success() {
        return Err(net_error_from_output("fetch structural ref", &out).to_string());
    }
    let tip = run_ok_with(
        git,
        bare,
        &["rev-parse", "--verify", "refs/sdh/structural-tip^{commit}"],
        &local_opts(),
    )?;
    Ok(stdout_text(&tip))
}

/// Git's URL matching ignores passwords but gives username-specific keys
/// precedence at the same path. A username may itself be a token. Supply
/// command-scope keys via the child's environment, including every push URL.
fn redirect_parameters(urls: &str) -> OsString {
    let mut params = std::env::var_os("GIT_CONFIG_PARAMETERS").unwrap_or_default();
    if !params.is_empty() {
        params.push(" ");
    }
    params.push("'http.followRedirects'='false'");
    for url in urls.lines() {
        let Some((scheme, rest)) = url.split_once("://") else {
            continue;
        };
        if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
            continue;
        }
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(authority_end);
        let authority = match authority.rsplit_once('@') {
            Some((userinfo, host)) => {
                format!("{}@{host}", userinfo.split(':').next().unwrap_or(""))
            }
            None => authority.to_owned(),
        };
        let key = format!("http.{scheme}://{authority}{path}.followRedirects");
        // Git's single-quoted key/value syntax also handles '=' in a URL.
        params.push(" '");
        params.push(key.replace('\'', "'\\''"));
        params.push("'='false'");
    }
    params
}

fn redirect_env(params: &OsStr) -> [(&str, &OsStr); 3] {
    let [prompt, gcm] = net_env();
    [prompt, gcm, ("GIT_CONFIG_PARAMETERS", params)]
}

fn remote_urls(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    push: bool,
    deadline: Instant,
) -> Result<String, NetError> {
    let mut args = vec!["remote", "get-url"];
    if push {
        args.extend(["--push", "--all"]);
    }
    args.push(remote);
    let out = run_git(
        git,
        repo,
        &args,
        &net_opts(
            &net_env(),
            deadline.saturating_duration_since(Instant::now()),
        ),
    )
    .map_err(net_error_from_run)?;
    if !out.status.success() {
        return Err(net_error_from_output("remote get-url", &out));
    }
    let urls = stdout_text(&out);
    if urls.is_empty() {
        return Err(NetError {
            kind: NetErrorKind::Other,
            message: "remote resolved to an empty URL".into(),
        });
    }
    Ok(urls)
}

/// Fetch exactly one remote branch into its tracking ref. Unlike an
/// all-heads fetch this costs one ref negotiation, so a revocation pass
/// does not spend its authority window on unrelated refs. `Ok(false)`: the
/// remote answered and has no such branch. Only Git's exact sentence proves
/// that; redirects are refused, and any other failure is an error to retry.
pub(crate) fn fetch_one_head_until(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    branch: &str,
    deadline: Instant,
) -> Result<bool, NetError> {
    validate_branch(branch).map_err(|message| NetError {
        kind: NetErrorKind::Other,
        message,
    })?;
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    let spec = refspec.as_str();
    let mut args: Vec<String> = LOW_SPEED_ARGS.iter().map(|a| a.to_string()).collect();
    args.extend(
        ["fetch", remote, "--prune", "--no-tags", "--refmap=", spec]
            .iter()
            .map(|a| a.to_string()),
    );
    let out = if github::authenticated(git, "fetch")? {
        github::run_repo(git, repo, remote, &args, None, deadline)?
    } else {
        let policy = redirect_parameters(&remote_urls(git, repo, remote, false, deadline)?);
        run_git(
            git,
            repo,
            &args,
            &net_opts(
                &redirect_env(&policy),
                deadline.saturating_duration_since(Instant::now()),
            ),
        )
        .map_err(net_error_from_run)?
    };
    if out.status.success() {
        Ok(true)
    } else if stderr_text(&out) == format!("fatal: couldn't find remote ref refs/heads/{branch}") {
        Ok(false)
    } else {
        Err(net_error_from_output("fetch", &out))
    }
}

pub(crate) fn fetch_shared_heads_observed(
    git: &GitBinary,
    repo: &Path,
    observe: impl FnOnce(&[&str]),
) -> Result<(), NetError> {
    fetch_args_observed(
        git,
        repo,
        "origin",
        NET_TIMEOUT,
        &[
            "--prune",
            "--no-tags",
            "--refmap=",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
        observe,
    )
}

pub(crate) fn is_shallow(git: &GitBinary, repo: &Path) -> Result<bool, String> {
    let out = run_ok(git, repo, &["rev-parse", "--is-shallow-repository"])?;
    Ok(String::from_utf8_lossy(&out.stdout).trim() == "true")
}

/// Deepen only named heads of the already bound origin. Marker bytes never
/// supply a Git argument (OID, URL, or refspec) to this operation.
pub(crate) fn deepen_enrolled_heads(
    git: &GitBinary,
    repo: &Path,
    branches: &[&str],
) -> Result<(), NetError> {
    let mut specs = Vec::new();
    for &branch in branches {
        validate_branch(branch).map_err(|message| NetError {
            kind: NetErrorKind::Other,
            message,
        })?;
        refuse_protected(branch).map_err(|message| NetError {
            kind: NetErrorKind::Other,
            message,
        })?;
        specs.push(format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"));
    }
    let extras = ["--deepen=128", "--no-tags", "--refmap="];
    let args = extras
        .into_iter()
        .chain(specs.iter().map(String::as_str))
        .collect::<Vec<_>>();
    fetch_args(git, repo, "origin", NET_TIMEOUT, &args)
}

fn fetch_args(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    timeout: Duration,
    extra: &[&str],
) -> Result<(), NetError> {
    fetch_args_observed(git, repo, remote, timeout, extra, |_| {})
}

fn fetch_args_observed(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    timeout: Duration,
    extra: &[&str],
    observe: impl FnOnce(&[&str]),
) -> Result<(), NetError> {
    validate_rev(remote).map_err(|m| NetError {
        kind: NetErrorKind::Other,
        message: m,
    })?;
    let env = net_env();
    let args: Vec<&str> = LOW_SPEED_ARGS
        .iter()
        .copied()
        .chain(["fetch", remote].into_iter())
        .chain(extra.iter().copied())
        .collect();
    observe(&args);
    let out = if github::authenticated(git, "fetch")? {
        let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
        github::run_repo(git, repo, remote, &args, None, Instant::now() + timeout)?
    } else {
        run_git(git, repo, &args, &net_opts(&env, timeout)).map_err(net_error_from_run)?
    };
    if out.status.success() {
        Ok(())
    } else {
        Err(net_error_from_output("fetch", &out))
    }
}

// ---------------------------------------------------------------------------
// Read-only queries
// ---------------------------------------------------------------------------

/// Resolve `rev` to a commit sha, `None` when it does not exist.
pub fn rev_parse(git: &GitBinary, repo: &Path, rev: &str) -> Result<Option<String>, String> {
    validate_rev(rev)?;
    let spec = format!("{}^{{commit}}", rev);
    let out = run_git(
        git,
        repo,
        &["rev-parse", "--verify", "--quiet", spec.as_str()],
        &RunOpts::LOCAL,
    )
    .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(Some(stdout_text(&out)));
    }
    if out.status.code() == Some(1) && out.stderr.is_empty() {
        return Ok(None);
    }
    Err(failure("rev-parse", &out))
}

/// Resolve a sequencer label by object identity only, never as a ref name.
pub(crate) fn unique_commit_prefix(
    git: &GitBinary,
    repo: &Path,
    prefix: &str,
) -> Result<String, String> {
    if !(4..=64).contains(&prefix.len()) || !prefix.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("incoming label has no commit id".into());
    }
    let out = run_ok(
        git,
        repo,
        &["rev-parse", &format!("--disambiguate={prefix}")],
    )?;
    let ids = stdout_text(&out);
    let mut lines = ids.lines();
    let id = lines
        .next()
        .filter(|_| lines.next().is_none())
        .ok_or_else(|| format!("unknown or ambiguous incoming object {prefix}"))?;
    if rev_parse(git, repo, id)?.as_deref() != Some(id) {
        return Err(format!("incoming object {id} is not a commit"));
    }
    Ok(id.to_owned())
}

pub fn merge_base(
    git: &GitBinary,
    repo: &Path,
    a: &str,
    b: &str,
) -> Result<Option<String>, String> {
    validate_rev(a)?;
    validate_rev(b)?;
    let out =
        run_git(git, repo, &["merge-base", a, b], &RunOpts::LOCAL).map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(Some(stdout_text(&out)));
    }
    if out.status.code() == Some(1) && out.stderr.is_empty() {
        return Ok(None);
    }
    Err(failure("merge-base", &out))
}

/// True when `a` is an ancestor of `b` (or equal).
pub fn is_ancestor(git: &GitBinary, repo: &Path, a: &str, b: &str) -> Result<bool, String> {
    is_ancestor_with(git, repo, a, b, &RunOpts::LOCAL)
}

fn is_ancestor_with(
    git: &GitBinary,
    repo: &Path,
    a: &str,
    b: &str,
    opts: &RunOpts,
) -> Result<bool, String> {
    validate_rev(a)?;
    validate_rev(b)?;
    let out = run_git(git, repo, &["merge-base", "--is-ancestor", a, b], opts)
        .map_err(|e| e.to_string())?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(failure("merge-base --is-ancestor", &out)),
    }
}

/// Blob sha of `path` at `rev`, `None` when the path (or the rev) is absent.
/// Callers that must tell the two apart resolve the rev with `rev_parse` first.
pub fn blob_sha_at(
    git: &GitBinary,
    repo: &Path,
    rev: &str,
    path: impl AsRef<Path>,
) -> Result<Option<String>, String> {
    validate_rev(rev)?;
    let spec = format!("{}:{}", rev, git_path(path.as_ref())?);
    let out = run_git(
        git,
        repo,
        &["rev-parse", "--verify", "--quiet", spec.as_str()],
        &RunOpts::LOCAL,
    )
    .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(Some(stdout_text(&out)));
    }
    if out.status.code() == Some(1) && out.stderr.is_empty() {
        return Ok(None);
    }
    Err(failure("rev-parse", &out))
}

/// Raw bytes of `path` at `rev` (what `git show <rev>:<path>` prints for a
/// blob), `None` when the path does not exist in that rev. Resolved in two
/// steps (sha, then `cat-file blob`) so "absent" never depends on parsing
/// git's error text.
pub fn show_file(
    git: &GitBinary,
    repo: &Path,
    rev: &str,
    path: impl AsRef<Path>,
) -> Result<Option<Vec<u8>>, String> {
    let Some(sha) = blob_sha_at(git, repo, rev, path)? else {
        return Ok(None);
    };
    let out = run_ok(git, repo, &["cat-file", "blob", sha.as_str()])?;
    Ok(Some(out.stdout))
}

/// Like `show_file`, but refuses a blob larger than `max_len` bytes (checked
/// with `git cat-file -s` before the content is read), so untrusted refs
/// cannot make the app load an arbitrary amount of data.
pub fn show_file_capped(
    git: &GitBinary,
    repo: &Path,
    rev: &str,
    path: impl AsRef<Path>,
    max_len: u64,
) -> Result<Option<Vec<u8>>, String> {
    let Some(sha) = blob_sha_at(git, repo, rev, path)? else {
        return Ok(None);
    };
    blob_capped(git, repo, &sha, max_len).map(Some)
}

pub(crate) fn blob_capped(
    git: &GitBinary,
    repo: &Path,
    sha: &str,
    max_len: u64,
) -> Result<Vec<u8>, String> {
    validate_rev(sha)?;
    let size = run_ok(git, repo, &["cat-file", "-s", sha])?;
    let size: u64 = stdout_text(&size)
        .parse()
        .map_err(|e| format!("git cat-file -s: bad size: {}", e))?;
    if size > max_len {
        return Err(format!(
            "blob is too large ({} bytes, limit {})",
            size, max_len
        ));
    }
    let out = run_ok(git, repo, &["cat-file", "blob", sha])?;
    Ok(out.stdout)
}

// ---------------------------------------------------------------------------
// Ref updates
// ---------------------------------------------------------------------------

/// Compare-and-swap ref update. `old: None` means "the ref must not exist".
/// `Ok(false)` when the current value did not match; `Err` for other failures.
pub fn update_ref_cas(
    git: &GitBinary,
    repo: &Path,
    refname: &str,
    new: &str,
    old: Option<&str>,
) -> Result<bool, String> {
    refuse_protected(refname)?;
    if !refname.starts_with("refs/") {
        return Err(format!("invalid ref name '{}'", refname));
    }
    validate_rev(new)?;
    let zero = "0".repeat(40);
    let old = old.unwrap_or(zero.as_str());
    validate_rev(old)?;
    let out = run_git(
        git,
        repo,
        &["update-ref", "--no-deref", refname, new, old],
        &RunOpts::LOCAL,
    )
    .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(true);
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("cannot lock ref")
        || err.contains("but expected")
        || err.contains("reference already exists")
    {
        return Ok(false);
    }
    Err(failure("update-ref", &out))
}

/// Branches checked out in ANY worktree of this repository (the main one, the
/// current one and every `git worktree add` one), as short names.
fn checked_out_branches(git: &GitBinary, repo: &Path) -> Result<Vec<String>, String> {
    let out = run_ok(git, repo, &["worktree", "list", "--porcelain"])?;
    let mut branches: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("branch "))
        .map(|b| short_branch(b.trim()).to_string())
        .collect();
    // `worktree list` already includes the current worktree; this is a cheap
    // second source in case the list is unavailable for it (e.g. bare layouts).
    if let Some(cur) = git_ops::current_branch(git, repo)? {
        branches.push(cur);
    }
    Ok(branches)
}

/// Err when `branch` is checked out anywhere (case-insensitively): moving a
/// checked-out branch behind the work tree's back would corrupt that checkout.
pub(crate) fn refuse_checked_out(
    git: &GitBinary,
    repo: &Path,
    branch: &str,
    hint: &str,
) -> Result<(), String> {
    if checked_out_branches(git, repo)?
        .iter()
        .any(|b| same_branch(b, branch))
    {
        return Err(format!("'{}' is a checked-out branch; {}", branch, hint));
    }
    Ok(())
}

/// Repo state from the real git dir (`rev-parse --git-path`), so it also works
/// when `.git` is a file (linked worktree, submodule).
pub(crate) fn repo_state(git: &GitBinary, repo: &Path) -> Result<RepoState, String> {
    let out = run_ok(
        git,
        repo,
        &[
            "rev-parse",
            "--git-path",
            "MERGE_HEAD",
            "--git-path",
            "rebase-merge",
            "--git-path",
            "rebase-apply",
        ],
    )?;
    let text = String::from_utf8_lossy(&out.stdout);
    let exists = |line: Option<&str>| {
        line.map(|l| {
            let p = PathBuf::from(l.trim());
            (if p.is_absolute() { p } else { repo.join(p) }).exists()
        })
        .unwrap_or(false)
    };
    let mut lines = text.lines();
    if exists(lines.next()) {
        return Ok(RepoState::MidMerge);
    }
    if exists(lines.next()) || exists(lines.next()) {
        return Ok(RepoState::MidRebase);
    }
    Ok(RepoState::Clean)
}

/// Move local `branch` (NOT the checked-out one) forward to `target_rev`
/// without touching the working tree. A missing local branch is created.
pub fn fast_forward_ref(
    git: &GitBinary,
    repo: &Path,
    branch: &str,
    target_rev: &str,
) -> Result<FfOutcome, String> {
    refuse_protected(branch)?;
    validate_branch(branch)?;
    validate_rev(target_rev)?;
    refuse_checked_out(git, repo, branch, "use merge_ff_only")?;
    let target = rev_parse(git, repo, target_rev)?
        .ok_or_else(|| format!("target '{}' does not exist", target_rev))?;
    let refname = format!("refs/heads/{}", branch);
    let Some(local) = rev_parse(git, repo, &refname)? else {
        return if update_ref_cas(git, repo, &refname, &target, None)? {
            Ok(FfOutcome::FastForwarded)
        } else {
            Err(format!("branch '{}' appeared concurrently", branch))
        };
    };
    if local == target {
        return Ok(FfOutcome::UpToDate);
    }
    if is_ancestor(git, repo, &target, &local)? {
        return Ok(FfOutcome::LocalAhead);
    }
    if is_ancestor(git, repo, &local, &target)? {
        return if update_ref_cas(git, repo, &refname, &target, Some(&local))? {
            Ok(FfOutcome::FastForwarded)
        } else {
            Err(format!("branch '{}' moved concurrently", branch))
        };
    }
    Ok(FfOutcome::Diverged)
}

/// The checked-out, non-protected branch of `repo`, with the repo in a clean
/// (not mid-merge / mid-rebase) state — the precondition of both merge fns.
fn checked_out_branch_for_merge(git: &GitBinary, repo: &Path) -> Result<String, String> {
    let branch = git_ops::current_branch(git, repo)?
        .ok_or_else(|| "HEAD is detached or unborn; refusing to merge".to_string())?;
    refuse_protected(&branch)?;
    match repo_state(git, repo)? {
        RepoState::Clean => Ok(branch),
        RepoState::MidMerge => Err("repository is in the middle of a merge".to_string()),
        RepoState::MidRebase => Err("repository is in the middle of a rebase".to_string()),
    }
}

/// Fast-forward the CURRENT branch to `upstream` (`git merge --ff-only`).
pub fn merge_ff_only(git: &GitBinary, repo: &Path, upstream: &str) -> Result<FfOutcome, String> {
    validate_rev(upstream)?;
    checked_out_branch_for_merge(git, repo)?;
    let head = rev_parse(git, repo, "HEAD")?.ok_or_else(|| "HEAD has no commit".to_string())?;
    let up = rev_parse(git, repo, upstream)?
        .ok_or_else(|| format!("upstream '{}' does not exist", upstream))?;
    if head == up {
        return Ok(FfOutcome::UpToDate);
    }
    if is_ancestor(git, repo, &up, &head)? {
        return Ok(FfOutcome::LocalAhead);
    }
    let out = run_git(
        git,
        repo,
        &["merge", "--ff-only", up.as_str()],
        &RunOpts::LOCAL,
    )
    .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(FfOutcome::FastForwarded);
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("Not possible to fast-forward") {
        return Ok(FfOutcome::Diverged);
    }
    Err(failure("merge --ff-only", &out))
}

/// Merge `upstream` into the CURRENT branch. On conflict the merge is aborted
/// (the files that conflicted are reported) and HEAD is verified restored.
///
/// Thin compatibility wrapper over `merge_or_abort_msg` (T-000248): the typed
/// `Failed` collapses into the old `String` error, the restoration state is
/// folded into its text since the old signature cannot carry it.
pub fn merge_or_abort(
    git: &GitBinary,
    repo: &Path,
    upstream: &str,
) -> Result<MergeOutcome, String> {
    match merge_or_abort_msg(git, repo, upstream, None, None)? {
        MergeAttempt::UpToDate => Ok(MergeOutcome::UpToDate),
        MergeAttempt::Merged => Ok(MergeOutcome::Merged),
        MergeAttempt::Conflict { files } => Ok(MergeOutcome::Conflict { files }),
        MergeAttempt::Failed { reason, restore } => Err(match restore {
            RestoreState::Untouched => reason,
            RestoreState::Restored => format!("{} (restored)", reason),
            RestoreState::Unconfirmed => {
                format!("{} (the repo could not be verified restored)", reason)
            }
        }),
    }
}

/// T-000248: how the work tree fared when a merge attempt failed — the
/// caller needs to know whether the repo is still trustworthy, not just
/// that the merge did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreState {
    /// Git never touched the repo (refused before starting).
    Untouched,
    /// The mid-merge state was aborted and HEAD/state verified restored.
    Restored,
    /// Restoration could not be confirmed — the caller must stop mutating
    /// this repo (no import, no commit, no push).
    Unconfirmed,
}

/// T-000248: the richer outcome of `merge_or_abort_msg` — the failure paths
/// carry the restoration state instead of a bare error string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeAttempt {
    UpToDate,
    Merged,
    Conflict {
        files: Vec<String>,
    },
    Failed {
        reason: String,
        restore: RestoreState,
    },
}

/// Merge `upstream` into the CURRENT branch, T-000248 style: the merge gets
/// an explicit "make a merge commit" flag set so user git config
/// (`merge.ff=only`, `branch.mergeOptions=--no-commit`, `merge.autoStash`)
/// cannot change the contract; `msg` supplies the commit message (trailer
/// included) instead of the default "Merge branch …" text; `expected_branch`
/// refuses to merge when the checked-out branch moved between the caller's
/// probe and this call (a stale pass must not merge origin of the OLD branch
/// into the NEW one). On conflict the merge is aborted and HEAD is verified
/// restored; on any failure the `RestoreState` says how much of the repo is
/// still trustworthy. A pre-existing mid-merge state is refused, never
/// aborted — "You have not concluded your merge" in the output marks OUR
/// `git merge` refused on a foreign merge, which we must not `merge --abort`.
pub fn merge_or_abort_msg(
    git: &GitBinary,
    repo: &Path,
    upstream: &str,
    msg: Option<&str>,
    expected_branch: Option<&str>,
) -> Result<MergeAttempt, String> {
    validate_rev(upstream)?;
    let cur = checked_out_branch_for_merge(git, repo)?;
    if let Some(expected) = expected_branch {
        if cur != expected {
            return Ok(MergeAttempt::Failed {
                reason: format!(
                    "the checked-out branch changed {} -> {} since the sync looked",
                    expected, cur
                ),
                restore: RestoreState::Untouched,
            });
        }
    }
    let head_before =
        rev_parse(git, repo, "HEAD")?.ok_or_else(|| "HEAD has no commit".to_string())?;
    // Resolve the upstream to a SHA once — a moving ref must not surprise
    // the merge between our ancestry check and the invocation.
    let up = rev_parse(git, repo, upstream)?
        .ok_or_else(|| format!("upstream '{}' does not exist", upstream))?;
    if is_ancestor(git, repo, &up, &head_before)? {
        return Ok(MergeAttempt::UpToDate);
    }
    let env: [(&str, &OsStr); 1] = [("GIT_MERGE_AUTOEDIT", OsStr::new("no"))];
    let mut args: Vec<String> = vec![
        "merge".into(),
        // Pin the contract against user config: allow ff when possible (the
        // callers only reach here on true divergence, so this is a safety
        // net), never squash, always commit, never autostash.
        "--ff".into(),
        "--no-squash".into(),
        "--commit".into(),
        "--no-autostash".into(),
    ];
    match msg {
        Some(m) => {
            args.push("-m".into());
            args.push(m.to_string());
        }
        None => args.push("--no-edit".into()),
    }
    args.push(up);
    let opts = RunOpts {
        env: &env,
        stdin: None,
        timeout: LOCAL_TIMEOUT,
    };
    let out = match run_git(git, repo, &args, &opts) {
        Ok(o) => o,
        Err(e) => {
            // The merge may have left MERGE_HEAD behind before being killed
            // (timeout) — the plain `?` of the old wrapper would leak it.
            return Ok(tidy_failed_merge(git, repo, &head_before, e.to_string()));
        }
    };
    if out.status.success() {
        // A merge process that exits 0 without producing a new HEAD is not
        // "merged" — the ancestry check ruled out already-contained, so a
        // moved HEAD is the only success proof we accept.
        return match rev_parse(git, repo, "HEAD") {
            Ok(Some(h)) if h != head_before => Ok(MergeAttempt::Merged),
            Ok(Some(_)) => Ok(MergeAttempt::Failed {
                reason: "git merge succeeded but HEAD did not move".to_string(),
                restore: RestoreState::Untouched,
            }),
            _ => Ok(MergeAttempt::Failed {
                reason: "could not verify HEAD after a successful merge".to_string(),
                restore: RestoreState::Unconfirmed,
            }),
        };
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("You have not concluded your merge") || stderr.contains("MERGE_HEAD exists")
    {
        // A foreign merge arrived between our Clean check and the command —
        // aborting it would destroy someone else's operation.
        return Ok(MergeAttempt::Failed {
            reason: "a merge started elsewhere while the sync was running".to_string(),
            restore: RestoreState::Unconfirmed,
        });
    }
    match repo_state(git, repo)? {
        RepoState::Clean => Ok(MergeAttempt::Failed {
            // Refused before touching anything (dirty overlap, no identity).
            reason: failure("merge", &out),
            restore: RestoreState::Untouched,
        }),
        RepoState::MidRebase => Ok(MergeAttempt::Failed {
            reason: "the repo ended mid-rebase after a failed merge".to_string(),
            restore: RestoreState::Unconfirmed,
        }),
        RepoState::MidMerge => {
            // OUR merge is mid-flight: list conflicts first, then abort — a
            // failed listing can never leave the repo stuck, and it is
            // reported instead of silently becoming "no conflicts".
            let (files, listing_err) =
                match run_ok(git, repo, &["diff", "--name-only", "--diff-filter=U", "-z"]) {
                    Ok(d) => (
                        d.stdout
                            .split(|b| *b == 0)
                            .filter(|s| !s.is_empty())
                            .map(|s| String::from_utf8_lossy(s).into_owned())
                            .collect::<Vec<String>>(),
                        None,
                    ),
                    Err(e) => (Vec::new(), Some(e.to_string())),
                };
            match abort_and_verify(git, repo, &head_before) {
                Ok(()) if !files.is_empty() => Ok(MergeAttempt::Conflict { files }),
                Ok(()) => Ok(MergeAttempt::Failed {
                    // Mid-merge with no unmerged files — e.g. a commit hook
                    // refused, or the listing itself failed. Either is a
                    // refusal, not a textual conflict.
                    reason: match listing_err {
                        Some(e) => format!(
                            "{}; listing conflicted files: {}",
                            failure("merge", &out),
                            e
                        ),
                        None => failure("merge", &out),
                    },
                    restore: RestoreState::Restored,
                }),
                Err(e) => Ok(MergeAttempt::Failed {
                    reason: e,
                    restore: RestoreState::Unconfirmed,
                }),
            }
        }
    }
}

/// After a merge invocation that never returned its Output (spawn error or
/// timeout kill): find out whether it left a mid-merge state and clean it
/// up the same way the nonzero path does.
fn tidy_failed_merge(
    git: &GitBinary,
    repo: &Path,
    head_before: &str,
    cause: String,
) -> MergeAttempt {
    let state = match repo_state(git, repo) {
        Ok(s) => s,
        Err(e) => {
            return MergeAttempt::Failed {
                reason: format!("{}; could not read the repo state: {}", cause, e),
                restore: RestoreState::Unconfirmed,
            }
        }
    };
    match state {
        RepoState::Clean => match rev_parse(git, repo, "HEAD") {
            Ok(Some(h)) if h == head_before => MergeAttempt::Failed {
                reason: cause,
                restore: RestoreState::Untouched,
            },
            _ => MergeAttempt::Failed {
                reason: format!("{}; HEAD moved but the repo reads clean", cause),
                restore: RestoreState::Unconfirmed,
            },
        },
        RepoState::MidMerge => match abort_and_verify(git, repo, head_before) {
            Ok(()) => MergeAttempt::Failed {
                reason: cause,
                restore: RestoreState::Restored,
            },
            Err(e) => MergeAttempt::Failed {
                reason: format!("{}; {}", cause, e),
                restore: RestoreState::Unconfirmed,
            },
        },
        RepoState::MidRebase => MergeAttempt::Failed {
            reason: format!("{}; the repo is mid-rebase", cause),
            restore: RestoreState::Unconfirmed,
        },
    }
}

/// `git merge --abort` and proof that HEAD and the repo state are back to
/// the pre-merge commit. An Err means the tree cannot be trusted.
fn abort_and_verify(git: &GitBinary, repo: &Path, head_before: &str) -> Result<(), String> {
    let abort = run_ok(git, repo, &["merge", "--abort"]);
    if let Err(e) = abort {
        return Err(format!("aborting the merge: {}", e));
    }
    match (rev_parse(git, repo, "HEAD"), repo_state(git, repo)) {
        (Ok(head), Ok(state)) => {
            if head.as_deref() == Some(head_before) && state == RepoState::Clean {
                Ok(())
            } else {
                Err("merge --abort did not restore the pre-merge state".to_string())
            }
        }
        (Err(e), _) | (_, Err(e)) => Err(format!("could not verify the repo after abort: {}", e)),
    }
}

// ---------------------------------------------------------------------------
// Writing objects / committing into a branch that is not checked out
// ---------------------------------------------------------------------------

/// `git hash-object --stdin --path=<rel_path>` WITHOUT `-w`: the blob id the
/// write path would produce for these bytes, in this repository's own
/// object format and under the same clean filters, with nothing stored.
/// Validation compares fetched object ids against exactly this value.
pub fn hash_object_compute(
    git: &GitBinary,
    repo: &Path,
    rel_path: impl AsRef<Path>,
    bytes: &[u8],
) -> Result<String, String> {
    let path_arg = format!("--path={}", git_path(rel_path.as_ref())?);
    let opts = RunOpts {
        env: &[],
        stdin: Some(bytes),
        timeout: LOCAL_TIMEOUT,
    };
    let out = run_ok_with(
        git,
        repo,
        &["hash-object", "--stdin", path_arg.as_str()],
        &opts,
    )?;
    Ok(stdout_text(&out))
}

/// `git hash-object --stdin --no-filters` WITHOUT `-w` and WITHOUT `--path`:
/// the blob id of exactly these raw bytes in this repository's own object
/// format, with nothing stored and no machine-specific clean/eol/encoding
/// filter consulted. Validation of fixed canonical payloads compares
/// against exactly this value, so a machine with different global Git
/// attributes computes the same id as the writer (which hashes the same
/// literal bytes with `--no-filters`).
pub fn hash_object_compute_raw(
    git: &GitBinary,
    repo: &Path,
    bytes: &[u8],
) -> Result<String, String> {
    let opts = RunOpts {
        env: &[],
        stdin: Some(bytes),
        timeout: LOCAL_TIMEOUT,
    };
    let out = run_ok_with(
        git,
        repo,
        &["hash-object", "--stdin", "--no-filters"],
        &opts,
    )?;
    Ok(stdout_text(&out))
}

/// `git hash-object -w --stdin --path=<rel_path>`: stores `bytes` as a blob,
/// applying the path's clean / eol filters exactly like a normal `git add`.
pub fn hash_object_write(
    git: &GitBinary,
    repo: &Path,
    rel_path: impl AsRef<Path>,
    bytes: &[u8],
) -> Result<String, String> {
    let path_arg = format!("--path={}", git_path(rel_path.as_ref())?);
    let opts = RunOpts {
        env: &[],
        stdin: Some(bytes),
        timeout: LOCAL_TIMEOUT,
    };
    let out = run_ok_with(
        git,
        repo,
        &["hash-object", "-w", "--stdin", path_arg.as_str()],
        &opts,
    )?;
    Ok(stdout_text(&out))
}

/// Deletes the temp index file when dropped, on every exit path.
struct TempIndex(PathBuf);

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        // `git read-tree` may leave a stale lock if it was killed.
        let mut lock = self.0.as_os_str().to_owned();
        lock.push(".lock");
        let _ = std::fs::remove_file(PathBuf::from(lock));
    }
}

static INDEX_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_index_path(git: &GitBinary, repo: &Path) -> Result<PathBuf, String> {
    let name = format!(
        "sdh-index-{}-{}",
        std::process::id(),
        INDEX_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let out = run_ok(git, repo, &["rev-parse", "--git-path", name.as_str()])?;
    let p = PathBuf::from(stdout_text(&out));
    Ok(if p.is_absolute() { p } else { repo.join(p) })
}

/// Commit `changes` onto `branch` (a branch that is NOT checked out) using
/// plumbing and a throw-away index: the working tree, the real index, HEAD and
/// the current branch are never touched. The ref is moved with a
/// compare-and-swap, so a concurrent move yields `RefMoved`, never a lost update.
pub fn commit_files_to_branch(
    git: &GitBinary,
    repo: &Path,
    branch: &str,
    changes: &[FileChange],
    message: &str,
    author_name: &str,
    author_email: &str,
) -> Result<BranchCommit, String> {
    commit_files_to_branch_inner(
        git,
        repo,
        branch,
        changes,
        message,
        author_name,
        author_email,
        &mut || {},
    )
}

/// Same as `commit_files_to_branch`; `before_cas` runs right before the ref
/// update. Production passes a no-op — the seam lets tests move the ref inside
/// the read-to-CAS window.
#[allow(clippy::too_many_arguments)]
fn commit_files_to_branch_inner(
    git: &GitBinary,
    repo: &Path,
    branch: &str,
    changes: &[FileChange],
    message: &str,
    author_name: &str,
    author_email: &str,
    before_cas: &mut dyn FnMut(),
) -> Result<BranchCommit, String> {
    refuse_protected(branch)?;
    validate_branch(branch)?;
    refuse_checked_out(git, repo, branch, "commit it with commit_paths")?;
    let refname = format!("refs/heads/{}", branch);
    let old = rev_parse(git, repo, &refname)?
        .ok_or_else(|| format!("branch '{}' does not exist", branch))?;
    let Some(new) = commit_tree_onto(git, repo, &old, changes, message, author_name, author_email)?
    else {
        return Ok(BranchCommit::NothingToCommit);
    };
    before_cas();
    if update_ref_cas(git, repo, &refname, &new, Some(&old))? {
        Ok(BranchCommit::Committed { sha: new })
    } else {
        Ok(BranchCommit::RefMoved)
    }
}

/// Commit `changes` onto `base` (any rev) with the throw-away-index plumbing
/// of `commit_files_to_branch` but WITHOUT moving any ref — the caller decides
/// what the commit is for (T-000256 pushes it as `<sha>:refs/heads/<branch>`:
/// a current branch that also holds unpushed user commits still publishes its
/// shared files, and only them). `Ok(None)` when the tree ends up equal to
/// `base`'s — nothing to commit.
pub fn commit_files_onto_rev(
    git: &GitBinary,
    repo: &Path,
    base: &str,
    changes: &[FileChange],
    message: &str,
    author_name: &str,
    author_email: &str,
) -> Result<Option<String>, String> {
    validate_rev(base)?;
    commit_tree_onto(git, repo, base, changes, message, author_name, author_email)
}

/// Build a commit of `changes` on `base` through plumbing and a throw-away
/// index; the working tree, the real index, HEAD and every ref stay
/// untouched. Returns the commit sha, or `None` when the resulting tree is
/// `base`'s own.
fn commit_tree_onto(
    git: &GitBinary,
    repo: &Path,
    base: &str,
    changes: &[FileChange],
    message: &str,
    author_name: &str,
    author_email: &str,
) -> Result<Option<String>, String> {
    if changes.is_empty() {
        return Ok(None);
    }
    let tree = tree_with_changes(git, repo, base, changes)?;
    let old_tree_spec = format!("{}^{{tree}}", base);
    let old_tree = stdout_text(&run_ok(
        git,
        repo,
        &["rev-parse", "--verify", old_tree_spec.as_str()],
    )?);
    if tree == old_tree {
        return Ok(None);
    }

    let mut msg = message.to_string();
    if !msg.ends_with('\n') {
        msg.push('\n');
    }
    let name_cfg = format!("user.name={}", author_name);
    let email_cfg = format!("user.email={}", author_email);
    let commit_opts = RunOpts {
        env: &[],
        stdin: Some(msg.as_bytes()),
        timeout: LOCAL_TIMEOUT,
    };
    let new = stdout_text(&run_ok_with(
        git,
        repo,
        &[
            "-c",
            name_cfg.as_str(),
            "-c",
            email_cfg.as_str(),
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            tree.as_str(),
            "-p",
            base,
        ],
        &commit_opts,
    )?);
    Ok(Some(new))
}

/// The `merge` attribute of `paths` as `rev` itself defines it, in the raw
/// `check-attr -z` form `<path>\0merge\0<value>\0`. Read through a throw-away
/// index: `check-attr --source` needs Git 2.40 (T-000327). The work tree and
/// the real index stay untouched and are not consulted.
pub(crate) fn merge_attributes_at(
    git: &GitBinary,
    repo: &Path,
    rev: &str,
    paths: &[&str],
) -> Result<Vec<u8>, String> {
    validate_rev(rev)?;
    let index = TempIndex(temp_index_path(git, repo)?);
    let env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", index.0.as_os_str())];
    let mut opts = RunOpts {
        env: &env,
        ..RunOpts::LOCAL
    };
    let _ = std::fs::remove_file(&index.0);
    run_ok_with(git, repo, &["read-tree", rev], &opts)?;
    let input: String = paths.iter().map(|path| format!("{path}\0")).collect();
    opts.stdin = Some(input.as_bytes());
    let args = ["check-attr", "--cached", "-z", "--stdin", "merge"];
    Ok(run_ok_with(git, repo, &args, &opts)?.stdout)
}

fn tree_with_changes(
    git: &GitBinary,
    repo: &Path,
    base: &str,
    changes: &[FileChange],
) -> Result<String, String> {
    // Validate every path before creating anything.
    let paths: Vec<String> = changes
        .iter()
        .map(|c| git_path(&c.rel_path))
        .collect::<Result<_, _>>()?;

    let index = TempIndex(temp_index_path(git, repo)?);
    let env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", index.0.as_os_str())];
    let idx_opts = RunOpts {
        env: &env,
        stdin: None,
        timeout: LOCAL_TIMEOUT,
    };

    // A stale file at this path (crashed run, recycled pid) must never act as a
    // starting index or block the lock; start clean.
    let _ = std::fs::remove_file(&index.0);
    run_ok_with(git, repo, &["read-tree", base], &idx_opts)?;
    // One process for the whole list: a chronology start rewrites thousands of
    // journals (T-000347). Mode 0 removes the path.
    let mut entries = String::new();
    for (change, path) in changes.iter().zip(&paths) {
        let (mode, sha) = match &change.content {
            Some(FileContent::Bytes(bytes)) => (
                "100644",
                hash_object_write(git, repo, &change.rel_path, bytes)?,
            ),
            // An existing blob rides through untouched — no clean filters on
            // bytes that are already clean, and the source mode rides with
            // it: `100755`/`120000` entries stay executable/symlink (T-000257).
            Some(FileContent::Blob { sha, mode }) => (mode.as_str(), sha.clone()),
            None => ("0", "0".repeat(40)),
        };
        entries.push_str(&format!("{mode} {sha}\t{path}\0"));
    }
    if !entries.is_empty() {
        let update = RunOpts {
            stdin: Some(entries.as_bytes()),
            ..idx_opts
        };
        run_ok_with(git, repo, &["update-index", "-z", "--index-info"], &update)?;
    }
    Ok(stdout_text(&run_ok_with(
        git,
        repo,
        &["write-tree"],
        &idx_opts,
    )?))
}

// ---------------------------------------------------------------------------
// Network: push
// ---------------------------------------------------------------------------

/// Push `branches` to `remote` in one `git push --porcelain` (never forced,
/// never a protected branch). A rejected branch is a per-branch outcome; only a
/// process-level failure (auth / network / timeout) is an `Err`.
pub fn push_branches(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    branches: &[&str],
) -> Result<Vec<(String, PushOutcome)>, NetError> {
    push_branches_with_timeout(git, repo, remote, branches, NET_TIMEOUT)
}

pub fn push_branches_with_timeout(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    branches: &[&str],
    timeout: Duration,
) -> Result<Vec<(String, PushOutcome)>, NetError> {
    let refuse = |m: String| NetError {
        kind: NetErrorKind::Other,
        message: m,
    };
    for b in branches {
        refuse_protected(b).map_err(refuse)?;
        validate_branch(b).map_err(refuse)?;
    }
    validate_rev(remote).map_err(refuse)?;
    if branches.is_empty() {
        return Ok(Vec::new());
    }
    github::may_publish(git)?;
    let mut args: Vec<String> = LOW_SPEED_ARGS.iter().map(|a| a.to_string()).collect();
    args.extend(["push".into(), "--porcelain".into(), remote.into()]);
    for b in branches {
        args.push(format!("refs/heads/{0}:refs/heads/{0}", b));
    }
    let out = if github::authenticated(git, "push")? {
        github::run_repo(git, repo, remote, &args, None, Instant::now() + timeout)?
    } else {
        run_git(git, repo, &args, &net_opts(&net_env(), timeout)).map_err(net_error_from_run)?
    };
    parse_push_output(
        branches,
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
        &out,
    )
}

/// Push `src:refs/heads/<branch>` pairs in one `git push --porcelain` (never
/// forced, never a protected branch). `src` may be any rev — e.g. a detached
/// commit publishing to a branch whose local tip must NOT travel (T-000256).
/// Outcomes come back keyed by `branch`, exactly like `push_branches`.
pub fn push_refs(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    refs: &[(&str, &str)],
) -> Result<Vec<(String, PushOutcome)>, NetError> {
    push_refspecs(git, repo, remote, refs, &[], false, None, None)
}

/// A lease is only a compare-and-swap here: we separately prove every
/// update fast-forwards the exact object in its lease.
pub(crate) fn push_refs_checked(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    refs: &[(&str, &str, Option<&str>)],
) -> Result<Vec<(String, PushOutcome)>, NetError> {
    push_refs_with_leases(git, repo, remote, refs, false, None)
}

/// Run the caller's authority fence at the actual process spawn, after all
/// local validation. Once spawned, an error is not proof that the ref is unchanged.
pub(crate) fn push_refs_checked_at_spawn(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    refs: &[(&str, &str, Option<&str>)],
    spawn: &mut PushSpawn<'_>,
) -> Result<Vec<(String, PushOutcome)>, (bool, NetError)> {
    push_refs_checked_at_spawn_until(git, repo, remote, refs, spawn, None)
}

/// Same spawn-fenced push with a bounded wait: revocation control writes
/// carry a few hundred bytes, so a push that cannot complete in this budget
/// is a degraded network to retry next pass — it must not eat the pending
/// exchange cleanup's fresh authority window.
pub(crate) fn push_refs_checked_at_spawn_until(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    refs: &[(&str, &str, Option<&str>)],
    spawn: &mut PushSpawn<'_>,
    deadline: Option<Instant>,
) -> Result<Vec<(String, PushOutcome)>, (bool, NetError)> {
    let mut dispatched = false;
    let mut tracked = |cmd: &mut Command| {
        let child = spawn(cmd)?;
        dispatched = true;
        Ok(child)
    };
    push_refs_with_leases_until(git, repo, remote, refs, false, Some(&mut tracked), deadline)
        .map_err(|e| (dispatched, e))
}

pub(crate) fn push_refs_checked_atomic(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    refs: &[(&str, &str, Option<&str>)],
) -> Result<Vec<(String, PushOutcome)>, NetError> {
    push_refs_with_leases(git, repo, remote, refs, true, None)
}

fn push_refs_with_leases(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    refs: &[(&str, &str, Option<&str>)],
    atomic: bool,
    at_spawn: Option<&mut PushSpawn<'_>>,
) -> Result<Vec<(String, PushOutcome)>, NetError> {
    push_refs_with_leases_until(git, repo, remote, refs, atomic, at_spawn, None)
}

fn push_refs_with_leases_until(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    refs: &[(&str, &str, Option<&str>)],
    atomic: bool,
    at_spawn: Option<&mut PushSpawn<'_>>,
    deadline: Option<Instant>,
) -> Result<Vec<(String, PushOutcome)>, NetError> {
    let mut pairs = Vec::with_capacity(refs.len());
    let mut leases = Vec::with_capacity(refs.len());
    for &(src, branch, expected) in refs {
        if let Some(old) = expected {
            if !is_ancestor_with(
                git,
                repo,
                old,
                src,
                &net_opts(
                    &[],
                    deadline.map_or(LOCAL_TIMEOUT, |d| {
                        d.saturating_duration_since(Instant::now())
                    }),
                ),
            )
            .map_err(|message| NetError {
                kind: NetErrorKind::Other,
                message,
            })? {
                return Err(NetError {
                    kind: NetErrorKind::Other,
                    message: format!(
                        "{branch}: proposed update does not fast-forward the fetched tip"
                    ),
                });
            }
        }
        pairs.push((src, branch));
        leases.push(format!(
            "--force-with-lease=refs/heads/{branch}:{}",
            expected.unwrap_or("")
        ));
    }
    push_refspecs(
        git, repo, remote, &pairs, &leases, atomic, at_spawn, deadline,
    )
}

/// `remote` is a remote name, or the canonical GitHub URL when `repo` is a bare
/// store of the caller that has no remote of its own.
fn push_refspecs(
    git: &GitBinary,
    repo: &Path,
    remote: &str,
    refs: &[(&str, &str)],
    leases: &[String],
    atomic: bool,
    at_spawn: Option<&mut PushSpawn<'_>>,
    deadline: Option<Instant>,
) -> Result<Vec<(String, PushOutcome)>, NetError> {
    let refuse = |m: String| NetError {
        kind: NetErrorKind::Other,
        message: m,
    };
    for (src, b) in refs {
        refuse_protected(b).map_err(&refuse)?;
        validate_branch(b).map_err(&refuse)?;
        validate_rev(src).map_err(&refuse)?;
    }
    validate_rev(remote).map_err(&refuse)?;
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let mut args: Vec<String> = LOW_SPEED_ARGS.iter().map(|a| a.to_string()).collect();
    args.extend(["push".into(), "--porcelain".into()]);
    if atomic {
        args.push("--atomic".into());
    }
    args.extend_from_slice(leases);
    let structural = remote.starts_with("https://");
    if !structural {
        github::may_publish(git)?;
    }
    args.push(if structural { "origin" } else { remote }.into());
    for (src, b) in refs {
        args.push(format!("{}:refs/heads/{}", src, b));
    }
    let out = if github::authenticated(git, "push")? {
        let deadline = deadline.unwrap_or_else(|| Instant::now() + NET_TIMEOUT);
        if structural {
            github::run_structural(git, repo, remote, &args, at_spawn, deadline)?
        } else {
            github::run_repo(git, repo, remote, &args, at_spawn, deadline)?
        }
    } else {
        let policy = redirect_parameters(&remote_urls(
            git,
            repo,
            remote,
            true,
            deadline.unwrap_or_else(|| Instant::now() + REVOCATION_OBSERVE_TIMEOUT),
        )?);
        run_git_with_spawn(
            git,
            repo,
            &args,
            &net_opts(&redirect_env(&policy), NET_TIMEOUT),
            at_spawn,
            deadline,
        )
        .map_err(net_error_from_run)?
    };
    let branches: Vec<&str> = refs.iter().map(|(_, b)| *b).collect();
    parse_push_output(
        &branches,
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
        &out,
    )
}

/// One status line of `git push --porcelain`:
/// `<flag>\t<from>:<to>\t<summary> [(<reason>)]`.
struct PushLine {
    flag: char,
    branch: String,
    summary: String,
}

fn parse_push_lines(stdout: &str) -> Vec<PushLine> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let flag = parts.next()?.chars().next().unwrap_or(' ');
            let refspec = parts.next()?;
            let summary = parts.next().unwrap_or("").trim().to_string();
            let to = refspec.rsplit(':').next()?;
            let branch = to.strip_prefix("refs/heads/")?.to_string();
            Some(PushLine {
                flag,
                branch,
                summary,
            })
        })
        .collect()
}

const PROTECTED_MARKERS: &[&str] = &[
    "gh006",
    "gh013",
    "protected branch",
    "repository rule violations",
    "rule violations",
];

fn has_protected_marker(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    PROTECTED_MARKERS.iter().any(|m| l.contains(m))
}

/// Reason text when the remote refused `branch` because it is protected.
fn protected_reason(
    branch: &str,
    summary: &str,
    stderr: &str,
    only_rejected: bool,
) -> Option<String> {
    if has_protected_marker(summary) {
        return Some(summary.to_string());
    }
    let strip = |l: &str| l.trim().trim_start_matches("remote:").trim().to_string();
    let ref_token = format!("refs/heads/{}", branch);
    let arrow = format!("{0} -> {0}", branch);
    // A stderr line naming this branch and carrying a marker.
    for line in stderr.lines() {
        if has_protected_marker(line) && (line.contains(&ref_token) || line.contains(&arrow)) {
            return Some(strip(line));
        }
    }
    // A single rejected branch + a marker anywhere in stderr (GH013 lists the
    // rule violations on following lines without naming the branch again).
    if only_rejected {
        if let Some(line) = stderr.lines().find(|l| has_protected_marker(l)) {
            return Some(strip(line));
        }
    }
    None
}

fn parse_push_output(
    branches: &[&str],
    stdout: &str,
    stderr: &str,
    out: &Output,
) -> Result<Vec<(String, PushOutcome)>, NetError> {
    let lines = parse_push_lines(stdout);
    if lines.is_empty() && !out.status.success() {
        return Err(net_error_from_output("push", out));
    }
    let stderr = redact_credentials(stderr);
    let rejected = lines.iter().filter(|l| l.flag == '!').count();
    let results = branches
        .iter()
        .map(|b| {
            let outcome = match lines.iter().find(|l| l.branch == *b) {
                None => PushOutcome::RejectedOther("git push reported no status".to_string()),
                Some(l) => match l.flag {
                    '=' => PushOutcome::UpToDate,
                    '!' => {
                        let low = l.summary.to_ascii_lowercase();
                        if let Some(reason) =
                            protected_reason(b, &l.summary, &stderr, rejected == 1)
                        {
                            PushOutcome::RejectedProtected(redact_credentials(&reason))
                        } else if low.contains("non-fast-forward")
                            || low.contains("fetch first")
                            || low.contains("stale info")
                        {
                            PushOutcome::RejectedNonFastForward
                        } else {
                            PushOutcome::RejectedOther(redact_credentials(&l.summary))
                        }
                    }
                    // ' ' fast-forward, '*' new ref, '+' forced (never requested), '-' delete.
                    _ => PushOutcome::Pushed,
                },
            };
            (b.to_string(), outcome)
        })
        .collect();
    Ok(results)
}

// ---------------------------------------------------------------------------
// F-000045: clone a repo that has no local folder
// ---------------------------------------------------------------------------

/// F-000045: production clone URL of a validated `owner/repo` GitHub name.
/// The PAT never appears here — `github.rs` hands it to one Git process
/// at a time, through that process's environment.
pub fn github_clone_url(github_name: &str) -> String {
    format!("https://github.com/{}.git", github_name)
}

/// F-000045: why preparing a clone target failed. `Invalid` leaves the target
/// exactly as it was; after `Failed` the target may hold leftovers of a partial
/// clone, which the caller must name and never bind as a success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloneTargetError {
    Invalid(String),
    Failed(NetError),
}

/// F-000045: what `prepare_clone_target` found / did at the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClonePrep {
    /// `git clone` ran. `checked_out` is false when the target branch has no
    /// `refs/remotes/origin/<branch>`: the default branch / HEAD that
    /// `git clone` picked is checked out, no branch is created — deliberately
    /// not an error (owner's decision, 2026-11-08).
    FreshClone { checked_out: bool },
    /// The target already held a clone of the same repo: nothing was touched —
    /// not the branch, the index, the working files or the remotes.
    ExistingClone,
}

/// `git clone --no-checkout <url> <target>` under the SDH account, with the
/// same timeout and credential hygiene as `fetch`: nothing in the URL, the
/// arguments or the new `.git/config`. The files come from
/// `checkout_remote_branch_if_present`, an ordinary Git process that honours
/// the user's line endings, long paths and filters. `cwd` must be an existing
/// absolute directory: the target may not exist yet, so it cannot host the run.
pub fn clone_repo(git: &GitBinary, url: &str, cwd: &Path, target: &Path) -> Result<(), NetError> {
    validate_rev(url).map_err(|m| NetError {
        kind: NetErrorKind::Other,
        message: m,
    })?;
    if !target.is_absolute() {
        return Err(NetError {
            kind: NetErrorKind::Other,
            message: format!("clone target must be absolute: {}", target.display()),
        });
    }
    let target = target.to_str().ok_or_else(|| NetError {
        kind: NetErrorKind::Other,
        message: "clone target is not valid Unicode".into(),
    })?;
    let mut args: Vec<String> = LOW_SPEED_ARGS.iter().map(|a| a.to_string()).collect();
    // The isolated process does not see the user's `core.longpaths`, and a
    // deep target needs it for the pack files already.
    args.extend(
        ["-c", "core.longpaths=true", "clone", "--no-checkout", "--"]
            .iter()
            .chain([&url, &target])
            .map(|a| a.to_string()),
    );
    let out = if github::authenticated(git, "clone")? {
        github::run_clone(git, url, &args, Instant::now() + NET_TIMEOUT)?
    } else {
        run_git(git, cwd, &args, &net_opts(&net_env(), NET_TIMEOUT)).map_err(net_error_from_run)?
    };
    if out.status.success() {
        Ok(())
    } else {
        Err(net_error_from_output("clone", &out))
    }
}

// ---------------------------------------------------------------------------
// F-000045 review: incomplete-clone marker
// ---------------------------------------------------------------------------

/// FNV-1a 64 — implemented inline because the hash must be stable across
/// releases: a marker written by an older build has to be found after an
/// update (`DefaultHasher` guarantees no such thing).
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// F-000045 review: path of the "this clone never finished" marker of
/// `target` — `<canonical-parent>/.sdh-clone-incomplete-<hash>`. Design
/// constraints:
/// * OUTSIDE the clone root — a file inside would dirty the worktree the
///   clone just produced;
/// * BOTH the marker's DIRECTORY and its FILENAME derive from the same
///   NORMALISED FILESYSTEM IDENTITY of the target, never from its spelling
///   (R2: `C:\work\repo`, `C:\work\.\repo`, `C:\work\repo\`,
///   `C:\work\..\work\repo` and a spelling through a parent junction/symlink
///   all name the same folder but hashed differently, so a retry that merely
///   spelled the folder differently missed the marker and bound an
///   incomplete clone) — see `clone_target_identity`;
/// * the directory is the parent OF THE IDENTITY, not the lexical
///   `target.parent()` (R4: a lexical parent let `target/.git/..` — or a
///   spelling through a target-level junction/symlink — resolve to the SAME
///   repo root while naming a DIFFERENT parent folder, so the retry looked
///   next to the alias instead of next to the real folder and sailed past
///   the marker). Whatever spelling names the target, the identity's parent
///   is the same physical folder, so the marker file always lands in the
///   very same place;
/// * `Ok(None)` when the target has no parent folder (a filesystem root —
///   the clone itself is refused there anyway), `Err` when the identity
///   could not be resolved at all (`clone_target_identity` names why).
/// Markers left by builds before R4 hashed the raw spelling and/or used the
/// lexical parent; they are no longer found and simply stay behind as inert
/// orphan files.
fn clone_incomplete_marker_resolved(target: &Path) -> Result<Option<PathBuf>, String> {
    Ok(marker_location_from_identity(clone_target_identity(
        target,
    )?))
}

/// The seam behind `clone_incomplete_marker_resolved`: `canonicalize` is
/// injected so tests can drive the "the existing ancestor cannot be
/// canonicalized" error through the whole marker layer, not just the
/// identity helper.
fn clone_incomplete_marker_resolved_with(
    target: &Path,
    canonicalize: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    Ok(marker_location_from_identity(clone_target_identity_with(
        target,
        canonicalize,
    )?))
}

/// The marker path for a resolved identity. `identity` is
/// `<canonical ancestor>/<missing leaf...>`, so its parent is that
/// canonicalized ancestor — the real folder the marker must sit next to
/// for every equivalent spelling of the target.
fn marker_location_from_identity(identity: PathBuf) -> Option<PathBuf> {
    let dir = identity.parent().filter(|d| !d.as_os_str().is_empty())?;
    let key = identity.to_string_lossy().replace(['/', '\\'], "/");
    #[cfg(windows)]
    let key = key.to_lowercase();
    Some(dir.join(format!(
        ".sdh-clone-incomplete-{:016x}",
        fnv1a64(key.as_bytes())
    )))
}

/// The marker location as a plain `Option` (creation's error path goes
/// through `mark_clone_incomplete`, the refusal's through
/// `prepare_clone_target`, both of which use `clone_incomplete_marker_resolved`
/// so an unresolvable identity can be told apart from "no parent folder").
pub(crate) fn clone_incomplete_marker(target: &Path) -> Option<PathBuf> {
    clone_incomplete_marker_resolved(target).ok().flatten()
}

/// R2: a canonical identity of `target`, stable across equivalent spellings.
/// The deepest ancestor of `target` that already exists (the target itself
/// when it does — the filesystem root of an absolute path always does) is
/// `canonicalize`d, which resolves junctions, symlinks, `.`/`..` and letter
/// case of the existing part (on Windows the result is a `\\?\` verbatim
/// path — fine, it only has to be deterministic). The remaining,
/// not-yet-existing components are appended and normalised LEXICALLY: `.` is
/// skipped, `..` pops the previous component without ever climbing above the
/// canonical ancestor. When NOTHING exists (`k == 0`, e.g. a relative path
/// whose every component is missing) there is no base to canonicalize and
/// the whole target is normalised lexically — still consistent between
/// spellings. When an ancestor WAS found but canonicalizing it fails, the
/// failure is PROPAGATED (R4: the old `unwrap_or_default()` silently dropped
/// the existing prefix, so for an existing target the identity collapsed to
/// the empty suffix — an empty/unstable key that collided on markers);
/// callers refuse the preparation instead of searching with an invented key.
fn clone_target_identity(target: &Path) -> Result<PathBuf, String> {
    clone_target_identity_with(target, Path::canonicalize)
}

/// The seam behind `clone_target_identity`: `canonicalize` is injected so
/// tests can drive the "an existing ancestor cannot be canonicalized" error
/// path — hard to trigger portably on a real filesystem.
fn clone_target_identity_with(
    target: &Path,
    canonicalize: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> Result<PathBuf, String> {
    let comps: Vec<Component<'_>> = target.components().collect();
    let prefix = |k: usize| comps[..k].iter().collect::<PathBuf>();
    // Deepest existing ancestor: start at the target itself and walk up.
    let mut k = comps.len();
    while k > 0 && !prefix(k).exists() {
        k -= 1;
    }
    // `canonicalize("")` fails, so a missing base (k == 0) stays lexical;
    // a FOUND base that fails to canonicalize is a real error (see above).
    let mut identity = if k > 0 {
        canonicalize(&prefix(k)).map_err(|e| {
            format!(
                "could not resolve the real path of {}: {}",
                prefix(k).display(),
                e
            )
        })?
    } else {
        PathBuf::new()
    };
    let base = identity.components().count();
    for c in &comps[k..] {
        match c {
            Component::Normal(s) => identity.push(s),
            Component::CurDir => {}
            // Pops only within the appended part: the ancestor's own
            // `..`-resolution is already baked into `canonicalize`.
            Component::ParentDir => {
                if identity.components().count() > base {
                    identity.pop();
                }
            }
            _ => {}
        }
    }
    Ok(identity)
}

/// Write the marker before the first mutation of a fresh clone target. The
/// content is the target path, so a human stumbling over the file knows what
/// it was for; only its existence is ever checked.
pub(crate) fn mark_clone_incomplete(target: &Path) -> Result<(), String> {
    let marker = clone_incomplete_marker_resolved(target)?.ok_or_else(|| {
        format!(
            "{} has no parent folder to hold the clone marker",
            target.display()
        )
    })?;
    std::fs::write(&marker, format!("{}\n", target.display()))
        .map_err(|e| format!("could not write {}: {}", marker.display(), e))
}

/// Remove the marker after a fully successful preparation. A missing marker
/// is fine; a removal that fails must not block the bind, so errors are
/// swallowed (the worst case is a spurious refusal on a later retry, never a
/// wrong attach).
pub(crate) fn clear_clone_incomplete_marker(target: &Path) {
    if let Some(marker) = clone_incomplete_marker(target) {
        let _ = std::fs::remove_file(marker);
    }
}

/// F-000045: fill the working tree of a fresh `clone --no-checkout`, on `branch`
/// when the remote has it. The exact ref `refs/remotes/origin/<branch>` decides
/// — a same-named tag does not count. `Ok(false)` when the ref is absent: the
/// default branch that `git clone` picked is checked out and no branch is
/// created; an empty repository, or a HEAD that names a missing branch, has
/// nothing to check out. A failure of the check or the checkout itself is a
/// real error (nothing is bound).
pub fn checkout_remote_branch_if_present(
    git: &GitBinary,
    target: &Path,
    branch: &str,
) -> Result<bool, String> {
    validate_branch(branch)?;
    let remote_ref = format!("refs/remotes/origin/{}", branch);
    let present = rev_parse(git, target, &remote_ref)?.is_some();
    if !present && rev_parse(git, target, "HEAD")?.is_none() {
        return Ok(false);
    }
    let local_ref = format!("refs/heads/{}", branch);
    if present && rev_parse(git, target, &local_ref)?.is_none() {
        // No local branch yet (the clone checked out a different default):
        // create one tracking the exact remote ref. Unlike `update_ref_cas`
        // this may name `main`/`master`: it creates a branch exactly at the
        // remote tip and checks it out — it never moves history.
        run_ok(
            git,
            target,
            &["branch", "--track", branch, remote_ref.as_str()],
        )?;
    }
    if present {
        run_ok(git, target, &["symbolic-ref", "HEAD", local_ref.as_str()])?;
    }
    // The same merge that `git clone` runs. `git checkout` exits with 0 even when
    // it could not write a file, and the missing file would look deleted.
    // A smudge filter (Git LFS) may go to the network with the user's own
    // login; like every such run, it must not wait for a prompt.
    let env = net_env();
    let opts = RunOpts {
        env: &env,
        ..RunOpts::LOCAL
    };
    run_ok_with(git, target, &["read-tree", "-m", "-u", "HEAD"], &opts)
        .map(|_| present)
        .map_err(|e| format!("checkout: {e}"))
}

/// F-000045: the origin fetch URL of a valid work-tree root at `target`.
/// `Err` (naming why) when the folder is not a git repository, is bare, is a
/// nested folder of another repo's work tree, or has no unambiguous
/// `remote.origin.url`. Reading the config through git — not by parsing
/// `.git/config` — also works when `.git` is a file (linked worktree).
pub fn origin_url_of_worktree_root(git: &GitBinary, target: &Path) -> Result<String, String> {
    let bare = run_ok(git, target, &["rev-parse", "--is-bare-repository"])?;
    if stdout_text(&bare) != "false" {
        return Err("bare repository: no working tree to attach".to_string());
    }
    let top = run_ok(git, target, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(stdout_text(&top));
    let same_dir = |a: &Path, b: &Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    if !same_dir(&top, target) {
        return Err(format!(
            "not the repository root (the work-tree root is {})",
            top.display()
        ));
    }
    let urls = config_get_all(git, target, "remote.origin.url")?;
    match urls.len() {
        1 => Ok(urls.into_iter().next().expect("len checked")),
        0 => Err("remote 'origin' is not configured".to_string()),
        _ => Err("remote 'origin' has several URLs".to_string()),
    }
}

/// F-000045: make `target` a clone of `github_name` fetched from `url`, or
/// verify that it already is one. Target classes:
/// * missing or an empty folder → `git clone` (+ the branch checkout). The
///   incomplete-clone marker is written to the target's canonical parent
///   BEFORE the first
///   mutation and removed only after clone AND checkout both succeeded — a
///   failure leaves it behind together with the leftovers it names;
/// * an existing clone of the same repo (origin matches `github_name` via the
///   exact GitHub matcher) → `ExistingClone`, nothing touched;
/// * anything else (a file, an unreadable folder, another repo, a non-empty
///   non-git folder, a nested folder of another repo) → `Invalid`;
/// * a target with a leftover incomplete-clone marker → `Invalid` naming the
///   marker (review follow-up: a valid `.git` plus a matching origin only
///   proves a non-bare root of the right repo — a clone whose checkout failed
///   looks exactly like that, and a blind retry would bind a broken tree).
///   Nothing is ever deleted for the user: the marker message names what to
///   remove by hand.
pub fn prepare_clone_target(
    git: &GitBinary,
    url: &str,
    github_name: &str,
    target: &Path,
    branch: &str,
) -> Result<ClonePrep, CloneTargetError> {
    let invalid = CloneTargetError::Invalid;
    // First, the unfinished-attempt marker: while it exists the folder's state
    // is unproven, so the target must not be adopted as an ExistingClone.
    // R4: a marker location that cannot even be RESOLVED is itself a refusal
    // — searching with an invented key could miss a leftover marker (binding
    // an incomplete clone) or collide with another target's.
    match clone_incomplete_marker_resolved(target) {
        Err(why) => return Err(invalid(why)),
        Ok(Some(marker)) => {
            if marker.exists() {
                return Err(invalid(format!(
                    "{} holds the leftovers of an unfinished clone attempt (marker {}); \
                     nothing was touched - delete the marker and, if unwanted, the folder, then retry",
                    target.display(),
                    marker.display()
                )));
            }
        }
        Ok(None) => {}
    }
    if target.exists() {
        if !target.is_dir() {
            return Err(invalid(format!("{} is a file", target.display())));
        }
        // A folder we cannot list is a refusal, not an "empty folder".
        let empty = std::fs::read_dir(target)
            .map_err(|e| invalid(format!("{} cannot be read: {}", target.display(), e)))?
            .next()
            .is_none();
        if !empty {
            let origin = origin_url_of_worktree_root(git, target).map_err(invalid)?;
            if !crate::git_ops::remote_matches_github(&origin, github_name) {
                return Err(invalid(format!(
                    "{} already holds another repository or foreign files",
                    target.display()
                )));
            }
            return Ok(ClonePrep::ExistingClone);
        }
    }
    // The picked folder is the clone root itself; git hosts the run from the
    // parent, which must exist (the target does not yet).
    let cwd = target.parent().ok_or_else(|| {
        invalid(format!(
            "{} has no parent folder to clone from",
            target.display()
        ))
    })?;
    if !cwd.is_dir() {
        return Err(invalid(format!(
            "the parent folder {} does not exist",
            cwd.display()
        )));
    }
    // An attempt that cannot start leaves no marker to delete by hand.
    github::ready(git).map_err(CloneTargetError::Failed)?;
    // Marker first (F-000045 review): from here on the target is mutated, and
    // until clone AND checkout both succeed its contents are unproven — a
    // partial clone looks exactly like a complete one. The marker sits in the
    // parent, so writing it cannot dirty anything git is about to create; if
    // the write itself fails, nothing has been cloned yet → `Invalid`.
    mark_clone_incomplete(target).map_err(invalid)?;
    let checked_out = match clone_repo(git, url, cwd, target) {
        // The marker stays after a failure — that is the point: the next
        // attempt at the same target is refused until the user has removed
        // the leftovers (and the marker) by hand.
        Err(e) => return Err(CloneTargetError::Failed(e)),
        Ok(()) => match checkout_remote_branch_if_present(git, target, branch) {
            Ok(checked_out) => checked_out,
            Err(e) => {
                return Err(CloneTargetError::Failed(NetError {
                    kind: NetErrorKind::Other,
                    message: e,
                }))
            }
        },
    };
    // Clone and checkout both succeeded (or there was nothing to check
    // out): the target is a proven clone, the marker can go. A failed
    // removal must not un-prove it, so errors are swallowed inside.
    clear_clone_incomplete_marker(target);
    Ok(ClonePrep::FreshClone { checked_out })
}

// ---------------------------------------------------------------------------
// Local repo config
// ---------------------------------------------------------------------------

/// `git config --local --get <key>`.
pub fn config_get(git: &GitBinary, repo: &Path, key: &str) -> Result<Option<String>, String> {
    validate_rev(key)?;
    let out = run_git(
        git,
        repo,
        &["config", "--local", "--get", key],
        &RunOpts::LOCAL,
    )
    .map_err(|e| e.to_string())?;
    if out.status.success() {
        let v = String::from_utf8_lossy(&out.stdout);
        return Ok(Some(v.trim_end_matches(['\r', '\n']).to_string()));
    }
    if out.status.code() == Some(1) {
        return Ok(None);
    }
    Err(failure("config", &out))
}

/// F-000045: every value of a (possibly multi-valued) local config key, via
/// `--get-all`. An absent key is an empty vec. The clone attach check uses it
/// so an ambiguous `remote.origin.url` is a refusal, not a silent pick.
pub fn config_get_all(git: &GitBinary, repo: &Path, key: &str) -> Result<Vec<String>, String> {
    validate_rev(key)?;
    let out = run_git(
        git,
        repo,
        &["config", "--local", "--get-all", key],
        &RunOpts::LOCAL,
    )
    .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect());
    }
    if out.status.code() == Some(1) {
        return Ok(Vec::new());
    }
    Err(failure("config", &out))
}

/// `git config --local <key> <value>`.
pub fn config_set(git: &GitBinary, repo: &Path, key: &str, value: &str) -> Result<(), String> {
    validate_rev(key)?;
    run_ok(git, repo, &["config", "--local", "--", key, value]).map(|_| ())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use tempfile::TempDir;

    fn gb() -> GitBinary {
        GitBinary::new(PathBuf::from("git"))
    }

    /// Run git, assert success, return trimmed stdout.
    fn g(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git invocation failed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn configure(dir: &Path) {
        g(dir, &["config", "user.email", "repo@example.com"]);
        g(dir, &["config", "user.name", "Repo User"]);
        g(dir, &["config", "core.autocrlf", "false"]);
        g(dir, &["config", "commit.gpgsign", "false"]);
    }

    /// bare remote + clone A (branch `dev` pushed, plus `shared`).
    struct Fixture {
        _tmp: TempDir,
        remote: PathBuf,
        a: PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = TempDir::new().unwrap();
        let remote = tmp.path().join("remote.git");
        fs::create_dir(&remote).unwrap();
        g(&remote, &["init", "--bare", "-q"]);
        g(&remote, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        let a = tmp.path().join("a");
        fs::create_dir(&a).unwrap();
        g(&a, &["init", "-q"]);
        g(&a, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(&a);
        g(&a, &["remote", "add", "origin", remote.to_str().unwrap()]);
        fs::write(a.join("README.md"), "hello\n").unwrap();
        g(&a, &["add", "."]);
        g(&a, &["commit", "-q", "-m", "init"]);
        g(&a, &["branch", "shared"]);
        g(&a, &["push", "-q", "origin", "dev", "shared"]);
        Fixture {
            _tmp: tmp,
            remote,
            a,
        }
    }

    fn clone_b(fx: &Fixture) -> PathBuf {
        let b = fx._tmp.path().join("b");
        g(
            fx._tmp.path(),
            &[
                "clone",
                "-c",
                "core.autocrlf=false",
                "-q",
                "-b",
                "dev",
                fx.remote.to_str().unwrap(),
                b.to_str().unwrap(),
            ],
        );
        configure(&b);
        b
    }

    fn commit_file(dir: &Path, name: &str, content: &str, msg: &str) -> String {
        fs::write(dir.join(name), content).unwrap();
        g(dir, &["add", name]);
        g(dir, &["commit", "-q", "-m", msg]);
        g(dir, &["rev-parse", "HEAD"])
    }

    fn change(path: &str, content: Option<&str>) -> FileChange {
        FileChange {
            rel_path: PathBuf::from(path),
            content: content.map(|c| FileContent::Bytes(c.as_bytes().to_vec())),
        }
    }

    // ----- pure helpers -------------------------------------------------

    #[test]
    fn protected_branch_detection() {
        assert!(is_protected_branch("master"));
        assert!(is_protected_branch("main"));
        assert!(is_protected_branch("refs/heads/master"));
        assert!(is_protected_branch("refs/heads/main"));
        assert!(is_protected_branch("Master"));
        assert!(is_protected_branch("MAIN"));
        assert!(is_protected_branch("refs/heads/Master"));
        assert!(is_protected_branch("REFS/HEADS/main"));
        assert!(!is_protected_branch("Mainline"));
        assert!(!is_protected_branch("dev"));
        assert!(!is_protected_branch("main2"));
        assert!(!is_protected_branch("feature/main"));
        assert!(!is_protected_branch("refs/remotes/origin/main"));
    }

    #[test]
    fn redacts_userinfo_from_urls() {
        assert_eq!(
            redact_credentials(
                "fatal: unable to access 'https://user:tok3n@github.com/o/r.git/': x"
            ),
            "fatal: unable to access 'https://github.com/o/r.git/': x"
        );
        assert_eq!(
            redact_credentials("https://ghp_abc@github.com/o/r and https://github.com/x"),
            "https://github.com/o/r and https://github.com/x"
        );
        assert_eq!(redact_credentials("no url here"), "no url here");
        assert_eq!(redact_credentials("ssh://git@host/x"), "ssh://host/x");
    }

    #[test]
    fn classifies_net_errors() {
        use NetErrorKind::*;
        let c = classify_net_stderr;
        assert_eq!(
            c("remote: Invalid username or password.\nfatal: Authentication failed for 'x'"),
            Auth
        );
        assert_eq!(c("fatal: could not read Username for 'https://github.com': terminal prompts disabled"), Auth);
        assert_eq!(c("git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository."), Auth);
        assert_eq!(
            c("fatal: unable to access 'x': The requested URL returned error: 403"),
            Auth
        );
        assert_eq!(
            c("fatal: unable to access 'x': Could not resolve host: github.com"),
            Network
        );
        assert_eq!(
            c("fatal: unable to access 'x': Failed to connect to github.com port 443"),
            Network
        );
        assert_eq!(
            c("fatal: '/nope' does not appear to be a git repository"),
            Network
        );
        assert_eq!(c("error: something odd"), Other);
    }

    #[test]
    fn git_path_validation() {
        assert_eq!(git_path(Path::new("docs/todo.md")).unwrap(), "docs/todo.md");
        assert_eq!(
            git_path(Path::new("./docs\\done.md"))
                .unwrap()
                .replace('\\', "/"),
            "docs/done.md"
        );
        assert!(git_path(Path::new("../x")).is_err());
        assert!(git_path(Path::new(".git/config")).is_err());
        assert!(git_path(Path::new("")).is_err());
        #[cfg(windows)]
        assert!(git_path(Path::new("C:\\x")).is_err());
        #[cfg(not(windows))]
        assert!(git_path(Path::new("/x")).is_err());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn branch_name_validation() {
        // Good: plain and hierarchical names, dots/dashes/underscores inside.
        for good in ["dev", "feature/x", "release-1.2", "a.b-c_d", "sdh/shared-1"] {
            assert!(validate_branch(good).is_ok(), "{good:?} should be valid");
        }
        // Bad: git check-ref-format rules, whole-name and per-component.
        for bad in [
            "",
            "-x",
            "a..b",
            "a b",
            "a:b",
            "refs/heads/x",
            "x.lock",
            "x/",
            "a~1",
            "a@{1}",
            "@",
            "HEAD",
            "head",
            // F-000045 review, per-'/'-component rules: a component may not
            // start with '.' nor end with '.lock' (git rejects these, the old
            // whole-name check let them through — the clone then silently
            // attached on the default branch).
            ".hidden",
            "dev/.hidden",
            "bad.lock/branch",
            "dev/",
        ] {
            assert!(validate_branch(bad).is_err(), "{bad:?} should be invalid");
        }
    }

    // ----- push output parser -------------------------------------------

    fn ok_output() -> Output {
        Command::new("git").arg("--version").output().unwrap()
    }

    fn failed_output(stderr: &str) -> Output {
        let mut o = Command::new("git")
            .arg("no-such-subcommand-xyz")
            .output()
            .unwrap();
        assert!(!o.status.success());
        o.stderr = stderr.as_bytes().to_vec();
        o
    }

    #[test]
    fn parses_push_porcelain_basic() {
        let stdout = "To /tmp/remote.git\n\
                      =\trefs/heads/a:refs/heads/a\t[up to date]\n \trefs/heads/b:refs/heads/b\tabc1234..def5678\n\
                      *\trefs/heads/c:refs/heads/c\t[new branch]\n\
                      !\trefs/heads/d:refs/heads/d\t[rejected] (non-fast-forward)\n\
                      !\trefs/heads/e:refs/heads/e\t[rejected] (fetch first)\n\
                      !\trefs/heads/f:refs/heads/f\t[remote rejected] (hook declined)\n\
                      Done\n";
        let r = parse_push_output(
            &["a", "b", "c", "d", "e", "f", "g"],
            stdout,
            "",
            &failed_output(""),
        )
        .unwrap();
        let m: Vec<_> = r.iter().map(|(_, o)| o.clone()).collect();
        assert_eq!(m[0], PushOutcome::UpToDate);
        assert_eq!(m[1], PushOutcome::Pushed);
        assert_eq!(m[2], PushOutcome::Pushed);
        assert_eq!(m[3], PushOutcome::RejectedNonFastForward);
        assert_eq!(m[4], PushOutcome::RejectedNonFastForward);
        assert!(matches!(&m[5], PushOutcome::RejectedOther(s) if s.contains("hook declined")));
        assert!(matches!(&m[6], PushOutcome::RejectedOther(_)));
        assert_eq!(r[0].0, "a");
    }

    #[test]
    fn parses_push_gh006_protected() {
        let stdout = "To https://github.com/o/r.git\n\
                      !\trefs/heads/dev:refs/heads/dev\t[remote rejected] (protected branch hook declined)\n\
                      Done\n";
        let stderr = "remote: error: GH006: Protected branch update failed for refs/heads/dev.        \n\
                      To https://github.com/o/r.git\n ! [remote rejected] dev -> dev (protected branch hook declined)\n";
        let r = parse_push_output(&["dev"], stdout, stderr, &failed_output(stderr)).unwrap();
        assert!(
            matches!(&r[0].1, PushOutcome::RejectedProtected(s) if s.contains("protected branch"))
        );
    }

    #[test]
    fn parses_push_gh013_rule_violations() {
        let stdout = "To https://github.com/o/r.git\n\
                      !\trefs/heads/dev:refs/heads/dev\t[remote rejected] (push declined due to repository rule violations)\n\
                      Done\n";
        let stderr = "remote: error: GH013: Repository rule violations found for refs/heads/dev.\n\
                      remote: - Cannot update this protected ref.\n";
        let r = parse_push_output(&["dev"], stdout, stderr, &failed_output(stderr)).unwrap();
        assert!(matches!(&r[0].1, PushOutcome::RejectedProtected(_)));
    }

    #[test]
    fn push_protected_marker_attributed_per_branch() {
        // Two rejections; stderr names only `dev`. `other` must not be flagged.
        let stdout = "!\trefs/heads/dev:refs/heads/dev\t[remote rejected] (hook declined)\n\
                      !\trefs/heads/other:refs/heads/other\t[remote rejected] (hook declined)\n";
        let stderr = "remote: error: GH006: Protected branch update failed for refs/heads/dev.\n";
        let r =
            parse_push_output(&["dev", "other"], stdout, stderr, &failed_output(stderr)).unwrap();
        assert!(matches!(&r[0].1, PushOutcome::RejectedProtected(_)));
        assert!(matches!(&r[1].1, PushOutcome::RejectedOther(_)));
    }

    #[test]
    fn push_process_failure_is_net_error_without_credentials() {
        let stderr = "fatal: Authentication failed for 'https://user:secret@github.com/o/r.git/'\n";
        let e = parse_push_output(&["dev"], "", stderr, &failed_output(stderr)).unwrap_err();
        assert_eq!(e.kind, NetErrorKind::Auth);
        assert!(!e.message.contains("secret"), "{}", e.message);
        assert!(e.message.contains("github.com"));
        // success with no lines -> per-branch fallback, not a panic
        let r = parse_push_output(&["dev"], "", "", &ok_output()).unwrap();
        assert!(matches!(&r[0].1, PushOutcome::RejectedOther(_)));
    }

    // ----- runner -------------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn run_git_kills_on_timeout() {
        let tmp = TempDir::new().unwrap();
        g(tmp.path(), &["init", "-q"]);
        let opts = RunOpts {
            env: &[],
            stdin: None,
            timeout: Duration::from_millis(300),
        };
        let started = Instant::now();
        let r = run_git(
            &gb(),
            tmp.path(),
            &["-c", "alias.slow=!sleep 30", "slow"],
            &opts,
        );
        assert!(matches!(r, Err(RunError::Timeout { .. })), "{r:?}");
        // Killed long before the 30 s sleep would have ended; the bound is generous
        // so a loaded machine does not flake it.
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(RunError::Timeout {
            cmd: "fetch".into(),
            after: Duration::from_secs(60)
        }
        .to_string()
        .contains("timed out"));
        assert_eq!(
            net_error_from_run(RunError::Timeout {
                cmd: "fetch".into(),
                after: Duration::from_secs(60)
            })
            .kind,
            NetErrorKind::Timeout
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn run_git_handles_large_output_and_stdin() {
        let fx = fixture();
        // ~1.5 MB through stdin and back through hash-object / cat-file.
        let big = vec![b'x'; 1_500_000];
        let sha = hash_object_write(&gb(), &fx.a, "big.txt", &big).unwrap();
        let out = run_ok(&gb(), &fx.a, &["cat-file", "blob", sha.as_str()]).unwrap();
        assert_eq!(out.stdout.len(), big.len());
    }

    // ----- fetch ---------------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn fetch_ok_and_unreachable() {
        let fx = fixture();
        let b = clone_b(&fx);
        commit_file(&fx.a, "n.txt", "1", "more");
        g(&fx.a, &["push", "-q", "origin", "dev"]);
        fetch(&gb(), &b, "origin").unwrap();
        assert_eq!(
            rev_parse(&gb(), &b, "origin/dev").unwrap().unwrap(),
            g(&fx.a, &["rev-parse", "HEAD"])
        );

        g(
            &b,
            &[
                "remote",
                "add",
                "ghost",
                fx._tmp.path().join("nope.git").to_str().unwrap(),
            ],
        );
        let e = fetch(&gb(), &b, "ghost").unwrap_err();
        assert_eq!(e.kind, NetErrorKind::Network, "{e}");
        assert!(!e.message.is_empty());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn fetch_does_not_leak_token_from_remote_url() {
        let fx = fixture();
        let b = clone_b(&fx);
        // Nothing listens on port 9 -> connection failure naming the URL.
        g(
            &b,
            &[
                "remote",
                "add",
                "tok",
                "http://user:supersecret@127.0.0.1:9/x.git",
            ],
        );
        let e = fetch_with_timeout(&gb(), &b, "tok", Duration::from_secs(20)).unwrap_err();
        assert!(!e.message.contains("supersecret"), "{}", e.message);
        assert!(matches!(
            e.kind,
            NetErrorKind::Network
                | NetErrorKind::Timeout
                | NetErrorKind::Auth
                | NetErrorKind::Other
        ));
    }

    // ----- queries -------------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn rev_parse_merge_base_is_ancestor() {
        let fx = fixture();
        let first = g(&fx.a, &["rev-parse", "HEAD"]);
        let second = commit_file(&fx.a, "n.txt", "1", "two");
        assert_eq!(rev_parse(&gb(), &fx.a, "HEAD").unwrap().unwrap(), second);
        assert_eq!(rev_parse(&gb(), &fx.a, "nope").unwrap(), None);
        assert_eq!(
            merge_base(&gb(), &fx.a, &first, &second).unwrap().unwrap(),
            first
        );
        assert!(is_ancestor(&gb(), &fx.a, &first, &second).unwrap());
        assert!(!is_ancestor(&gb(), &fx.a, &second, &first).unwrap());
        assert!(rev_parse(&gb(), &fx.a, "--all").is_err());
        g(&fx.a, &["checkout", "-q", "--orphan", "island"]);
        let island = commit_file(&fx.a, "i.txt", "i", "island");
        assert_eq!(merge_base(&gb(), &fx.a, &second, &island).unwrap(), None);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn show_file_and_blob_sha() {
        let fx = fixture();
        fs::create_dir_all(fx.a.join("docs")).unwrap();
        fs::write(fx.a.join("docs/todo.md"), b"line\r\nbytes\n").unwrap();
        g(&fx.a, &["add", "."]);
        g(&fx.a, &["commit", "-q", "-m", "docs"]);
        let sha = blob_sha_at(&gb(), &fx.a, "HEAD", "docs/todo.md")
            .unwrap()
            .unwrap();
        assert_eq!(sha, g(&fx.a, &["rev-parse", "HEAD:docs/todo.md"]));
        assert_eq!(
            show_file(&gb(), &fx.a, "HEAD", "docs/todo.md")
                .unwrap()
                .unwrap(),
            b"line\r\nbytes\n"
        );
        assert_eq!(
            show_file(&gb(), &fx.a, "HEAD", "docs/none.md").unwrap(),
            None
        );
        assert_eq!(
            blob_sha_at(&gb(), &fx.a, "HEAD~1", "docs/todo.md").unwrap(),
            None
        );
        assert!(show_file(&gb(), &fx.a, "HEAD", "../x").is_err());
    }

    // ----- update_ref_cas / fast_forward_ref ------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn update_ref_cas_match_and_mismatch() {
        let fx = fixture();
        let first = g(&fx.a, &["rev-parse", "HEAD"]);
        let second = commit_file(&fx.a, "n.txt", "1", "two");
        // create: must not exist
        assert!(update_ref_cas(&gb(), &fx.a, "refs/heads/t1", &first, None).unwrap());
        assert!(!update_ref_cas(&gb(), &fx.a, "refs/heads/t1", &second, None).unwrap());
        // match
        assert!(update_ref_cas(&gb(), &fx.a, "refs/heads/t1", &second, Some(&first)).unwrap());
        // mismatch
        assert!(!update_ref_cas(&gb(), &fx.a, "refs/heads/t1", &first, Some(&first)).unwrap());
        assert_eq!(g(&fx.a, &["rev-parse", "t1"]), second);
        // protected refused before git
        let nogit = GitBinary::new(PathBuf::from("/definitely/not/git"));
        let e = update_ref_cas(&nogit, &fx.a, "refs/heads/main", &first, None).unwrap_err();
        assert!(e.contains("protected"), "{e}");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn fast_forward_ref_outcomes() {
        let fx = fixture();
        let b = clone_b(&fx);
        let base = g(&b, &["rev-parse", "HEAD"]);
        // Remote moves `shared` ahead via clone A.
        g(&fx.a, &["checkout", "-q", "shared"]);
        let ahead = commit_file(&fx.a, "s.txt", "s", "shared ahead");
        g(&fx.a, &["push", "-q", "origin", "shared"]);
        fetch(&gb(), &b, "origin").unwrap();

        // B has no local `shared` -> Missing -> created.
        assert_eq!(
            fast_forward_ref(&gb(), &b, "shared", "origin/shared").unwrap(),
            FfOutcome::FastForwarded
        );
        assert_eq!(g(&b, &["rev-parse", "shared"]), ahead);
        // now equal
        assert_eq!(
            fast_forward_ref(&gb(), &b, "shared", "origin/shared").unwrap(),
            FfOutcome::UpToDate
        );
        // roll the local branch back -> fast-forward
        g(&b, &["branch", "-f", "shared", &base]);
        assert_eq!(
            fast_forward_ref(&gb(), &b, "shared", "origin/shared").unwrap(),
            FfOutcome::FastForwarded
        );
        assert_eq!(g(&b, &["rev-parse", "shared"]), ahead);
        // local ahead of target
        g(&b, &["checkout", "-q", "shared"]);
        commit_file(&b, "l.txt", "l", "local only");
        g(&b, &["checkout", "-q", "dev"]);
        assert_eq!(
            fast_forward_ref(&gb(), &b, "shared", "origin/shared").unwrap(),
            FfOutcome::LocalAhead
        );
        // diverged: remote also moves
        g(&fx.a, &["checkout", "-q", "shared"]);
        commit_file(&fx.a, "r.txt", "r", "remote too");
        g(&fx.a, &["push", "-q", "origin", "shared"]);
        fetch(&gb(), &b, "origin").unwrap();
        let before = g(&b, &["rev-parse", "shared"]);
        assert_eq!(
            fast_forward_ref(&gb(), &b, "shared", "origin/shared").unwrap(),
            FfOutcome::Diverged
        );
        assert_eq!(g(&b, &["rev-parse", "shared"]), before);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn fast_forward_ref_refuses_current_protected_and_bad_target() {
        let fx = fixture();
        let e = fast_forward_ref(&gb(), &fx.a, "dev", "shared").unwrap_err();
        assert!(e.contains("checked-out"), "{e}");
        let e = fast_forward_ref(&gb(), &fx.a, "Dev", "shared").unwrap_err();
        assert!(e.contains("checked-out"), "{e}");
        let nogit = GitBinary::new(PathBuf::from("/definitely/not/git"));
        for p in [
            "master",
            "main",
            "refs/heads/main",
            "Master",
            "MAIN",
            "refs/heads/Main",
        ] {
            let e = fast_forward_ref(&nogit, &fx.a, p, "shared").unwrap_err();
            assert!(e.contains("protected"), "{e}");
        }
        assert!(fast_forward_ref(&gb(), &fx.a, "shared", "no-such-rev").is_err());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_ff_only_outcomes() {
        let fx = fixture();
        let b = clone_b(&fx);
        assert_eq!(
            merge_ff_only(&gb(), &b, "origin/dev").unwrap(),
            FfOutcome::UpToDate
        );
        let new = commit_file(&fx.a, "n.txt", "1", "ahead");
        g(&fx.a, &["push", "-q", "origin", "dev"]);
        fetch(&gb(), &b, "origin").unwrap();
        assert_eq!(
            merge_ff_only(&gb(), &b, "origin/dev").unwrap(),
            FfOutcome::FastForwarded
        );
        assert_eq!(g(&b, &["rev-parse", "HEAD"]), new);
        assert!(b.join("n.txt").exists());
        // local ahead
        commit_file(&b, "l.txt", "l", "local");
        assert_eq!(
            merge_ff_only(&gb(), &b, "origin/dev").unwrap(),
            FfOutcome::LocalAhead
        );
        // diverge
        commit_file(&fx.a, "r.txt", "r", "remote");
        g(&fx.a, &["push", "-q", "origin", "dev"]);
        fetch(&gb(), &b, "origin").unwrap();
        let head = g(&b, &["rev-parse", "HEAD"]);
        assert_eq!(
            merge_ff_only(&gb(), &b, "origin/dev").unwrap(),
            FfOutcome::Diverged
        );
        assert_eq!(g(&b, &["rev-parse", "HEAD"]), head);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_fns_refuse_protected_current_branch() {
        let fx = fixture();
        g(&fx.a, &["checkout", "-q", "-b", "master"]);
        assert!(merge_ff_only(&gb(), &fx.a, "shared")
            .unwrap_err()
            .contains("protected"));
        assert!(merge_or_abort(&gb(), &fx.a, "shared")
            .unwrap_err()
            .contains("protected"));
    }

    // ----- commit_files_to_branch ----------------------------------------

    struct Snapshot {
        status: String,
        head: String,
        branch: String,
        index_bytes: Vec<u8>,
        cached: String,
    }

    fn snapshot(repo: &Path) -> Snapshot {
        let status = g(repo, &["status", "--porcelain"]); // may refresh the index
        Snapshot {
            status,
            head: g(repo, &["rev-parse", "HEAD"]),
            branch: g(repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
            index_bytes: fs::read(repo.join(".git/index")).unwrap(),
            cached: g(repo, &["diff", "--cached"]),
        }
    }

    fn assert_untouched(before: &Snapshot, repo: &Path) {
        let after_index = fs::read(repo.join(".git/index")).unwrap();
        assert_eq!(before.index_bytes, after_index, "real index changed");
        let after = snapshot(repo);
        assert_eq!(before.status, after.status);
        assert_eq!(before.head, after.head);
        assert_eq!(before.branch, after.branch);
        assert_eq!(before.cached, after.cached);
        let leftovers: Vec<_> = fs::read_dir(repo.join(".git"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("sdh-index"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp index left behind: {leftovers:?}"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_attributes_come_from_the_commit_not_from_the_work_tree() {
        let fx = fixture();
        commit_file(
            &fx.a,
            ".gitattributes",
            "*.md merge=sdh\n\"with space.json\" merge=sdhclocks\n",
            "attributes",
        );
        let rev = g(&fx.a, &["rev-parse", "HEAD"]);
        // Neither the work tree nor the real index may answer for the commit.
        fs::write(fx.a.join(".gitattributes"), "* merge=staged\n").unwrap();
        g(&fx.a, &["add", ".gitattributes"]);
        fs::write(fx.a.join(".gitattributes"), "* merge=worktree\n").unwrap();
        let snap = snapshot(&fx.a);
        let paths = ["docs/absent.md", "with space.json", "plain.txt"];
        let actual = merge_attributes_at(&gb(), &fx.a, &rev, &paths).unwrap();
        assert_eq!(
            String::from_utf8(actual).unwrap(),
            "docs/absent.md\0merge\0sdh\0\
             with space.json\0merge\0sdhclocks\0\
             plain.txt\0merge\0unspecified\0"
        );
        assert_untouched(&snap, &fx.a);
        assert!(merge_attributes_at(&gb(), &fx.a, "--source=HEAD", &paths).is_err());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn commit_to_branch_add_modify_delete() {
        let fx = fixture();
        // Dirty the work tree + stage something so "untouched" is meaningful.
        fs::write(fx.a.join("untracked.txt"), "u").unwrap();
        fs::write(fx.a.join("README.md"), "edited locally\n").unwrap();
        fs::write(fx.a.join("staged.txt"), "s").unwrap();
        g(&fx.a, &["add", "staged.txt"]);
        let snap = snapshot(&fx.a);
        let shared_before = g(&fx.a, &["rev-parse", "shared"]);

        // add
        let r = commit_files_to_branch(
            &gb(),
            &fx.a,
            "shared",
            &[
                change("docs/todo.md", Some("- [ ] T-1\n")),
                change("docs/done.md", Some("d\n")),
            ],
            "chore(sdh-sync): add",
            "Helper",
            "helper@example.com",
        )
        .unwrap();
        let BranchCommit::Committed { sha } = r else {
            panic!("{r:?}")
        };
        assert_eq!(g(&fx.a, &["rev-parse", "shared"]), sha);
        assert_eq!(g(&fx.a, &["rev-parse", &format!("{sha}^")]), shared_before);
        assert_eq!(g(&fx.a, &["show", "shared:docs/todo.md"]), "- [ ] T-1");
        // README on the branch is the committed one, not the dirty work-tree one.
        assert_eq!(g(&fx.a, &["show", "shared:README.md"]), "hello");
        assert_untouched(&snap, &fx.a);

        // modify
        let r = commit_files_to_branch(
            &gb(),
            &fx.a,
            "shared",
            &[change("docs/todo.md", Some("- [x] T-1\n"))],
            "chore(sdh-sync): mod",
            "Helper",
            "helper@example.com",
        )
        .unwrap();
        assert!(matches!(r, BranchCommit::Committed { .. }));
        assert_eq!(g(&fx.a, &["show", "shared:docs/todo.md"]), "- [x] T-1");
        assert_eq!(g(&fx.a, &["show", "shared:docs/done.md"]), "d");

        // delete
        let r = commit_files_to_branch(
            &gb(),
            &fx.a,
            "shared",
            &[
                change("docs/done.md", None),
                change("docs/never-existed.md", None),
            ],
            "chore(sdh-sync): del",
            "Helper",
            "helper@example.com",
        )
        .unwrap();
        assert!(matches!(r, BranchCommit::Committed { .. }));
        assert_eq!(
            blob_sha_at(&gb(), &fx.a, "shared", "docs/done.md").unwrap(),
            None
        );
        assert!(blob_sha_at(&gb(), &fx.a, "shared", "docs/todo.md")
            .unwrap()
            .is_some());
        assert_untouched(&snap, &fx.a);
        assert_eq!(
            fs::read_to_string(fx.a.join("README.md")).unwrap(),
            "edited locally\n"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn commit_to_branch_nothing_to_commit() {
        let fx = fixture();
        let before = g(&fx.a, &["rev-parse", "shared"]);
        // identical content
        let r = commit_files_to_branch(
            &gb(),
            &fx.a,
            "shared",
            &[change("README.md", Some("hello\n"))],
            "m",
            "H",
            "h@example.com",
        )
        .unwrap();
        assert_eq!(r, BranchCommit::NothingToCommit);
        // delete of an absent file
        let r = commit_files_to_branch(
            &gb(),
            &fx.a,
            "shared",
            &[change("nope.md", None)],
            "m",
            "H",
            "h@example.com",
        )
        .unwrap();
        assert_eq!(r, BranchCommit::NothingToCommit);
        // no changes at all
        let r =
            commit_files_to_branch(&gb(), &fx.a, "shared", &[], "m", "H", "h@example.com").unwrap();
        assert_eq!(r, BranchCommit::NothingToCommit);
        assert_eq!(g(&fx.a, &["rev-parse", "shared"]), before);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn commit_to_branch_ref_moved() {
        let fx = fixture();
        let snap = snapshot(&fx.a);
        let mut moved_to = String::new();
        let r = commit_files_to_branch_inner(
            &gb(),
            &fx.a,
            "shared",
            &[change("a.txt", Some("a"))],
            "mine",
            "H",
            "h@example.com",
            &mut || {
                // Somebody else commits to the same branch inside the window.
                let r = commit_files_to_branch(
                    &gb(),
                    &fx.a,
                    "shared",
                    &[change("other.txt", Some("o"))],
                    "theirs",
                    "Other",
                    "o@example.com",
                )
                .unwrap();
                let BranchCommit::Committed { sha } = r else {
                    panic!("{r:?}")
                };
                moved_to = sha;
            },
        )
        .unwrap();
        assert_eq!(r, BranchCommit::RefMoved);
        // Their commit stands; ours was not applied.
        assert_eq!(g(&fx.a, &["rev-parse", "shared"]), moved_to);
        assert_eq!(blob_sha_at(&gb(), &fx.a, "shared", "a.txt").unwrap(), None);
        assert_untouched(&snap, &fx.a);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn commit_to_branch_identity_and_message() {
        let fx = fixture();
        let r = commit_files_to_branch(
            &gb(),
            &fx.a,
            "shared",
            &[change("a.txt", Some("a"))],
            "chore(sdh-sync): who",
            "Sync Bot",
            "bot@example.org",
        )
        .unwrap();
        assert!(matches!(r, BranchCommit::Committed { .. }));
        assert_eq!(
            g(&fx.a, &["log", "-1", "--format=%an|%ae|%cn|%ce", "shared"]),
            "Sync Bot|bot@example.org|Sync Bot|bot@example.org"
        );
        assert_eq!(
            g(&fx.a, &["log", "-1", "--format=%s", "shared"]),
            "chore(sdh-sync): who"
        );
        // repo config untouched
        assert_eq!(g(&fx.a, &["config", "user.name"]), "Repo User");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn commit_to_branch_refusals() {
        let fx = fixture();
        let nogit = GitBinary::new(PathBuf::from("/definitely/not/git"));
        let ch = [change("a.txt", Some("a"))];
        for p in [
            "main",
            "master",
            "refs/heads/main",
            "Master",
            "MAIN",
            "refs/heads/Main",
        ] {
            let e = commit_files_to_branch(&nogit, &fx.a, p, &ch, "m", "H", "h@e.com").unwrap_err();
            assert!(e.contains("protected"), "{e}");
        }
        // current branch
        let e = commit_files_to_branch(&gb(), &fx.a, "dev", &ch, "m", "H", "h@e.com").unwrap_err();
        assert!(e.contains("checked-out"), "{e}");
        let e = commit_files_to_branch(&gb(), &fx.a, "Dev", &ch, "m", "H", "h@e.com").unwrap_err();
        assert!(e.contains("checked-out"), "{e}");
        // missing branch
        let e =
            commit_files_to_branch(&gb(), &fx.a, "ghost", &ch, "m", "H", "h@e.com").unwrap_err();
        assert!(e.contains("does not exist"), "{e}");
        // bad path -> error, no temp index left
        let snap = snapshot(&fx.a);
        let e = commit_files_to_branch(
            &gb(),
            &fx.a,
            "shared",
            &[change("../evil", Some("x"))],
            "m",
            "H",
            "h@e.com",
        )
        .unwrap_err();
        assert!(e.contains("repo-relative"), "{e}");
        assert_untouched(&snap, &fx.a);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn commit_to_branch_removes_temp_index_on_error() {
        let fx = fixture();
        // Force a failure after the temp index exists: break update-index via a
        // path git refuses in the index (embedded `.git` handled earlier, so use
        // a name that hash-object accepts but update-index --cacheinfo rejects).
        let r = commit_files_to_branch(
            &gb(),
            &fx.a,
            "shared",
            &[change("a//b", Some("x"))],
            "m",
            "H",
            "h@e.com",
        );
        // Whether git normalises or rejects the path, no temp index may remain.
        let _ = r;
        let leftovers = fs::read_dir(fx.a.join(".git"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("sdh-index"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn hash_object_applies_path_filters() {
        let fx = fixture();
        fs::write(fx.a.join(".gitattributes"), "*.md text eol=lf\n").unwrap();
        let sha = hash_object_write(&gb(), &fx.a, "x.md", b"a\r\nb\r\n").unwrap();
        let blob = run_ok(&gb(), &fx.a, &["cat-file", "blob", sha.as_str()]).unwrap();
        assert_eq!(blob.stdout, b"a\nb\n");
        let sha = hash_object_write(&gb(), &fx.a, "x.bin", b"a\r\nb\r\n").unwrap();
        let blob = run_ok(&gb(), &fx.a, &["cat-file", "blob", sha.as_str()]).unwrap();
        assert_eq!(blob.stdout, b"a\r\nb\r\n");
    }

    // ----- push -----------------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn push_branches_outcomes() {
        let fx = fixture();
        let b = clone_b(&fx);

        // New branch + existing up-to-date one.
        g(&fx.a, &["branch", "fresh"]);
        let r = push_branches(&gb(), &fx.a, "origin", &["fresh", "shared"]).unwrap();
        assert_eq!(r[0], ("fresh".to_string(), PushOutcome::Pushed));
        assert_eq!(r[1], ("shared".to_string(), PushOutcome::UpToDate));

        // Fast-forward push.
        let new = commit_file(&fx.a, "n.txt", "1", "ahead");
        let r = push_branches(&gb(), &fx.a, "origin", &["dev"]).unwrap();
        assert_eq!(r, vec![("dev".to_string(), PushOutcome::Pushed)]);
        assert_eq!(g(&fx.remote, &["rev-parse", "dev"]), new);

        // B did not fetch -> its commit on dev is non-fast-forward.
        commit_file(&b, "other.txt", "o", "b side");
        let r = push_branches(&gb(), &b, "origin", &["dev"]).unwrap();
        assert_eq!(
            r,
            vec![("dev".to_string(), PushOutcome::RejectedNonFastForward)]
        );
        assert_eq!(
            g(&fx.remote, &["rev-parse", "dev"]),
            new,
            "remote must be unchanged"
        );

        // One call, mixed result.
        g(&b, &["branch", "only-b"]);
        let r = push_branches(&gb(), &b, "origin", &["dev", "only-b"]).unwrap();
        assert_eq!(r[0].1, PushOutcome::RejectedNonFastForward);
        assert_eq!(r[1].1, PushOutcome::Pushed);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn push_branches_refuses_protected_before_spawning() {
        let fx = fixture();
        let nogit = GitBinary::new(PathBuf::from("/definitely/not/git"));
        for p in [
            "main",
            "master",
            "refs/heads/master",
            "Master",
            "MAIN",
            "refs/heads/Main",
        ] {
            let e = push_branches(&nogit, &fx.a, "origin", &["dev", p]).unwrap_err();
            assert_eq!(e.kind, NetErrorKind::Other);
            assert!(e.message.contains("protected"), "{}", e.message);
        }
        assert!(push_branches(&gb(), &fx.a, "origin", &[])
            .unwrap()
            .is_empty());
        // nothing reached the remote
        assert!(g(&fx.remote, &["branch", "--list", "main", "master"]).is_empty());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn push_to_unreachable_remote_is_net_error() {
        let fx = fixture();
        g(
            &fx.a,
            &[
                "remote",
                "add",
                "ghost",
                fx._tmp.path().join("nope.git").to_str().unwrap(),
            ],
        );
        let e = push_branches(&gb(), &fx.a, "ghost", &["dev"]).unwrap_err();
        assert_eq!(e.kind, NetErrorKind::Network, "{e}");
    }

    // ----- config ---------------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn config_get_set_local() {
        let fx = fixture();
        assert_eq!(config_get(&gb(), &fx.a, "sdh.branches").unwrap(), None);
        config_set(&gb(), &fx.a, "sdh.branches", "dev,shared").unwrap();
        assert_eq!(
            config_get(&gb(), &fx.a, "sdh.branches").unwrap().as_deref(),
            Some("dev,shared")
        );
        assert_eq!(
            g(&fx.a, &["config", "--local", "sdh.branches"]),
            "dev,shared"
        );
        config_set(&gb(), &fx.a, "sdh.branches", "-weird").unwrap();
        assert_eq!(
            config_get(&gb(), &fx.a, "sdh.branches").unwrap().as_deref(),
            Some("-weird")
        );
        assert!(config_get(&gb(), &fx.a, "--list").is_err());
    }

    // ----- F-000045: clone -------------------------------------------------

    #[test]
    fn github_clone_url_is_plain_https() {
        // Production builder — checked separately from the transport, which
        // tests drive with a local path.
        assert_eq!(
            github_clone_url("owner/repo"),
            "https://github.com/owner/repo.git"
        );
    }

    /// A bare remote with `default` as its HEAD plus one commit on every name
    /// in `branches`, pushed from a throw-away seed clone.
    fn bare_remote(tmp: &TempDir, name: &str, default: &str, branches: &[&str]) -> PathBuf {
        let remote = tmp.path().join(name);
        fs::create_dir(&remote).unwrap();
        g(&remote, &["init", "--bare", "-q"]);
        let head = format!("refs/heads/{default}");
        g(&remote, &["symbolic-ref", "HEAD", head.as_str()]);
        let seed = tmp.path().join(format!("{name}-seed"));
        fs::create_dir(&seed).unwrap();
        g(&seed, &["init", "-q"]);
        g(&seed, &["symbolic-ref", "HEAD", head.as_str()]);
        configure(&seed);
        g(
            &seed,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        fs::write(seed.join("README.md"), "hello\n").unwrap();
        g(&seed, &["add", "."]);
        g(&seed, &["commit", "-q", "-m", "init"]);
        let default_ref = format!("HEAD:refs/heads/{default}");
        g(&seed, &["push", "-q", "origin", default_ref.as_str()]);
        for b in branches {
            let spec = format!("HEAD:refs/heads/{b}");
            g(&seed, &["push", "-q", "origin", spec.as_str()]);
        }
        remote
    }

    const CLONE_GH: &str = "owner/repo";

    /// Point a clone's origin at a fictive GitHub URL (no fetch ever happens —
    /// the matcher only reads the config), so the local-path origin used for
    /// cloning looks like the production remote.
    fn fake_github_origin(dir: &Path, github_name: &str) {
        let url = github_clone_url(github_name);
        g(dir, &["remote", "set-url", "origin", url.as_str()]);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_fresh_into_missing_and_empty_folder() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "dev", &["shared"]);
        let url = remote.to_string_lossy().into_owned();

        // Missing folder.
        let target = tmp.path().join("missing");
        assert_eq!(
            prepare_clone_target(&gb(), &url, CLONE_GH, &target, "dev").unwrap(),
            ClonePrep::FreshClone { checked_out: true }
        );
        assert_eq!(
            g(&target, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "dev",
            "the default branch is already dev: checkout is a no-op"
        );
        assert_eq!(g(&target, &["config", "branch.dev.remote"]), "origin");

        // Empty folder: git clones into it as-is (no extra name appended).
        let empty = tmp.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert_eq!(
            prepare_clone_target(&gb(), &url, CLONE_GH, &empty, "dev").unwrap(),
            ClonePrep::FreshClone { checked_out: true }
        );
        assert!(empty.join(".git").exists());
        assert_eq!(g(&empty, &["rev-parse", "--abbrev-ref", "HEAD"]), "dev");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_prefers_the_configured_branch_over_dev() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "dev", &["shared"]);
        let url = remote.to_string_lossy().into_owned();
        let target = tmp.path().join("t");
        assert_eq!(
            prepare_clone_target(&gb(), &url, CLONE_GH, &target, "shared").unwrap(),
            ClonePrep::FreshClone { checked_out: true }
        );
        assert_eq!(g(&target, &["rev-parse", "--abbrev-ref", "HEAD"]), "shared");
        // A tracking branch was created from the exact remote ref.
        assert_eq!(g(&target, &["config", "branch.shared.remote"]), "origin");
        assert_eq!(
            g(&target, &["config", "branch.shared.merge"]),
            "refs/heads/shared"
        );
        assert_eq!(
            g(&target, &["rev-parse", "shared"]),
            g(&target, &["rev-parse", "origin/shared"])
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_without_dev_keeps_the_default_branch() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "main", &[]);
        let url = remote.to_string_lossy().into_owned();
        let target = tmp.path().join("t");

        // Bare remote default `main`, no configured branch → dev is wanted but
        // missing: attach succeeds on `main`, no `dev` is created.
        assert_eq!(
            prepare_clone_target(&gb(), &url, CLONE_GH, &target, "dev").unwrap(),
            ClonePrep::FreshClone { checked_out: false }
        );
        assert_eq!(g(&target, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
        assert!(g(&target, &["branch", "--list", "dev"]).is_empty());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_with_missing_configured_branch_never_falls_back_to_dev() {
        let tmp = TempDir::new().unwrap();
        // Default `main` and a `dev` branch: the configured `staging` does not
        // exist — the default branch stays and neither branch is created.
        let remote = bare_remote(&tmp, "remote.git", "main", &["dev"]);
        let url = remote.to_string_lossy().into_owned();
        let target = tmp.path().join("t");
        assert_eq!(
            prepare_clone_target(&gb(), &url, CLONE_GH, &target, "staging").unwrap(),
            ClonePrep::FreshClone { checked_out: false }
        );
        assert_eq!(g(&target, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
        assert!(g(&target, &["branch", "--list", "staging"]).is_empty());
        assert!(
            g(&target, &["branch", "--list", "dev"]).is_empty(),
            "no silent dev fallback"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_a_same_named_tag_is_not_a_branch() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "main", &[]);
        // A tag named `dev` on the remote, but no `dev` branch.
        let seed = tmp.path().join("remote.git-seed");
        g(&seed, &["tag", "dev"]);
        g(&seed, &["push", "-q", "origin", "refs/tags/dev"]);
        let url = remote.to_string_lossy().into_owned();
        let target = tmp.path().join("t");
        assert_eq!(
            prepare_clone_target(&gb(), &url, CLONE_GH, &target, "dev").unwrap(),
            ClonePrep::FreshClone { checked_out: false }
        );
        // The tag came down with the clone, but HEAD stayed on the default
        // branch and no local `dev` branch was created from it.
        assert_eq!(g(&target, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
        assert!(
            !g(&target, &["tag", "--list", "dev"]).is_empty(),
            "the tag exists locally"
        );
        assert!(g(&target, &["branch", "--list", "dev"]).is_empty());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_binds_a_repository_with_nothing_to_check_out() {
        let tmp = TempDir::new().unwrap();
        // No commit at all.
        let empty = tmp.path().join("empty.git");
        fs::create_dir(&empty).unwrap();
        g(&empty, &["init", "--bare", "-q"]);
        // HEAD names a branch that was never pushed.
        let dangling = bare_remote(&tmp, "dangling.git", "dev", &[]);
        g(&dangling, &["symbolic-ref", "HEAD", "refs/heads/gone"]);
        for (name, remote, branch) in [("a", &empty, "dev"), ("b", &dangling, "staging")] {
            let target = tmp.path().join(name);
            assert_eq!(
                prepare_clone_target(&gb(), remote.to_str().unwrap(), CLONE_GH, &target, branch)
                    .unwrap(),
                ClonePrep::FreshClone { checked_out: false }
            );
            assert!(target.join(".git").is_dir());
            assert!(!clone_incomplete_marker(&target).unwrap().exists());
        }
        // The configured branch is there, whatever HEAD says.
        let target = tmp.path().join("c");
        assert_eq!(
            prepare_clone_target(&gb(), dangling.to_str().unwrap(), CLONE_GH, &target, "dev")
                .unwrap(),
            ClonePrep::FreshClone { checked_out: true }
        );
        assert!(target.join("README.md").is_file());
        assert_eq!(g(&target, &["status", "--porcelain"]), "");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_a_failed_checkout_keeps_the_marker() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "dev", &[]);
        // The commit and its tree arrive, the file's content does not.
        let blob = g(&remote, &["rev-parse", "dev:README.md"]);
        let object = remote.join("objects").join(&blob[..2]).join(&blob[2..]);
        #[cfg(windows)]
        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut mode = fs::metadata(&object).unwrap().permissions();
            mode.set_readonly(false);
            fs::set_permissions(&object, mode).unwrap();
        }
        fs::remove_file(&object).unwrap();
        let target = tmp.path().join("t");
        let e = prepare_clone_target(&gb(), remote.to_str().unwrap(), CLONE_GH, &target, "dev")
            .unwrap_err();
        assert!(
            matches!(&e, CloneTargetError::Failed(n) if n.message.contains("checkout")),
            "{e:?}"
        );
        assert!(clone_incomplete_marker(&target).unwrap().exists());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn fetching_one_head_tells_an_absent_branch_from_a_failure() {
        let fx = fixture();
        let until = || Instant::now() + NET_TIMEOUT;
        let one = |remote, branch| fetch_one_head_until(&gb(), &fx.a, remote, branch, until());
        assert_eq!(one("origin", "dev"), Ok(true));
        assert_eq!(one("origin", "absent"), Ok(false));
        let dead = fx._tmp.path().join("dead.git");
        g(&fx.a, &["remote", "add", "dead", dead.to_str().unwrap()]);
        assert!(one("dead", "dev").is_err());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_existing_same_repo_attaches_without_touching_it() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "dev", &["shared"]);
        let url = remote.to_string_lossy().into_owned();
        let target = tmp.path().join("t");
        prepare_clone_target(&gb(), &url, CLONE_GH, &target, "dev").unwrap();
        // The local-path origin does not match the GitHub name: swap in a
        // fictive GitHub origin (never fetched) and re-run as the user would.
        fake_github_origin(&target, "Owner/Repo");
        g(&target, &["checkout", "-q", "shared"]);
        fs::write(target.join("README.md"), "local edit\n").unwrap();
        let head = g(&target, &["rev-parse", "HEAD"]);

        assert_eq!(
            prepare_clone_target(&gb(), &url, "owner/repo", &target, "dev").unwrap(),
            ClonePrep::ExistingClone
        );
        // Branch, HEAD, index and working files are untouched until the
        // normal sync runs.
        assert_eq!(g(&target, &["rev-parse", "--abbrev-ref", "HEAD"]), "shared");
        assert_eq!(g(&target, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            fs::read_to_string(target.join("README.md")).unwrap(),
            "local edit\n"
        );
        assert!(g(&target, &["status", "--porcelain"]).contains("README.md"));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_rejects_a_foreign_clone_and_never_touches_it() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "dev", &[]);
        let url = remote.to_string_lossy().into_owned();
        let target = tmp.path().join("t");
        prepare_clone_target(&gb(), &url, CLONE_GH, &target, "dev").unwrap();
        fake_github_origin(&target, "owner/elsewhere");
        let head = g(&target, &["rev-parse", "HEAD"]);

        let e = prepare_clone_target(&gb(), &url, "owner/repo", &target, "dev").unwrap_err();
        match &e {
            CloneTargetError::Invalid(m) => {
                assert!(m.contains("another repository"), "{m}")
            }
            other => panic!("expected Invalid, got {other:?}"),
        }
        assert_eq!(g(&target, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            g(&target, &["config", "--local", "remote.origin.url"]),
            "https://github.com/owner/elsewhere.git"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_rejects_file_non_git_and_nested_folders() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "dev", &[]);
        let url = remote.to_string_lossy().into_owned();

        // A file.
        let file = tmp.path().join("a-file");
        fs::write(&file, "x").unwrap();
        let e = prepare_clone_target(&gb(), &url, CLONE_GH, &file, "dev").unwrap_err();
        assert!(
            matches!(&e, CloneTargetError::Invalid(m) if m.contains("is a file")),
            "{e:?}"
        );

        // A non-empty non-git folder.
        let plain = tmp.path().join("plain");
        fs::create_dir_all(plain.join("stuff")).unwrap();
        fs::write(plain.join("stuff/keep.txt"), "x").unwrap();
        let e = prepare_clone_target(&gb(), &url, CLONE_GH, &plain, "dev").unwrap_err();
        assert!(matches!(&e, CloneTargetError::Invalid(_)), "{e:?}");
        assert!(plain.join("stuff/keep.txt").exists(), "nothing was deleted");

        // A nested folder inside another repo's work tree.
        let clone_dir = tmp.path().join("clone");
        prepare_clone_target(&gb(), &url, CLONE_GH, &clone_dir, "dev").unwrap();
        fake_github_origin(&clone_dir, CLONE_GH);
        let nested = clone_dir.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("x.txt"), "x").unwrap();
        let e = prepare_clone_target(&gb(), &url, CLONE_GH, &nested, "dev").unwrap_err();
        assert!(
            matches!(&e, CloneTargetError::Invalid(m) if m.contains("not the repository root")),
            "{e:?}"
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_from_an_unreachable_remote_is_a_net_failure() {
        let tmp = TempDir::new().unwrap();
        let url = tmp.path().join("nope.git").to_string_lossy().into_owned();
        let target = tmp.path().join("t");
        let e = prepare_clone_target(&gb(), &url, CLONE_GH, &target, "dev").unwrap_err();
        match e {
            CloneTargetError::Failed(net) => assert_eq!(net.kind, NetErrorKind::Network),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_success_and_checkout_skip_clear_the_marker() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "dev", &[]);
        let url = remote.to_string_lossy().into_owned();

        // A full success (clone + checkout) removes the marker.
        let target = tmp.path().join("t");
        prepare_clone_target(&gb(), &url, CLONE_GH, &target, "dev").unwrap();
        assert!(!clone_incomplete_marker(&target)
            .expect("target has a parent")
            .exists());

        // The justified checkout skip (branch absent on the remote) is also a
        // fully proven clone — the marker must not survive it either.
        let other_remote = bare_remote(&tmp, "other.git", "main", &[]);
        let other_url = other_remote.to_string_lossy().into_owned();
        let other = tmp.path().join("t2");
        assert_eq!(
            prepare_clone_target(&gb(), &other_url, CLONE_GH, &other, "dev").unwrap(),
            ClonePrep::FreshClone { checked_out: false }
        );
        assert!(!clone_incomplete_marker(&other)
            .expect("target has a parent")
            .exists());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_failure_leaves_the_marker_and_a_retry_is_refused() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "dev", &[]);
        let url = remote.to_string_lossy().into_owned();
        let target = tmp.path().join("t");

        // The clone itself fails: the marker must stay behind.
        let dead = tmp.path().join("nope.git").to_string_lossy().into_owned();
        assert!(matches!(
            prepare_clone_target(&gb(), &dead, CLONE_GH, &target, "dev"),
            Err(CloneTargetError::Failed(_))
        ));
        let marker = clone_incomplete_marker(&target).unwrap();
        assert!(marker.exists(), "the marker must outlive the failed clone");
        assert_ne!(marker.parent(), Some(target.as_path()));

        // A retry at the SAME target is refused before anything is touched —
        // even with a perfectly good remote — and names the leftover.
        let e = prepare_clone_target(&gb(), &url, CLONE_GH, &target, "dev").unwrap_err();
        match &e {
            CloneTargetError::Invalid(m) => assert!(
                m.contains("unfinished clone") && m.contains(".sdh-clone-incomplete-"),
                "{m}"
            ),
            other => panic!("expected Invalid, got {other:?}"),
        }
        assert!(marker.exists(), "the refusal deletes nothing");

        // A different target never collides with the leftover marker.
        let elsewhere = tmp.path().join("elsewhere");
        prepare_clone_target(&gb(), &url, CLONE_GH, &elsewhere, "dev").unwrap();
    }

    // ----- R2: marker identity vs equivalent target spellings -------------

    #[test]
    fn clone_marker_identity_is_stable_across_equivalent_spellings() {
        let tmp = TempDir::new().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let target = sub.join("repo"); // the leaf does NOT exist

        mark_clone_incomplete(&target).unwrap();
        let marker = clone_incomplete_marker(&target).expect("target has a parent");
        assert!(marker.exists());
        // R4: the marker lives next to the target's REAL folder (the parent of
        // the canonical identity), which is `sub` here — compared through
        // `canonicalize` because on Windows the identity's parent is a
        // verbatim `\\?\` path.
        assert_eq!(
            marker.parent().and_then(|p| p.canonicalize().ok()),
            sub.canonicalize().ok(),
            "the marker lives in the target's parent folder"
        );

        // The same folder, spelled differently — every spelling must find
        // the very same marker file.
        let dot = PathBuf::from(sub.join(".")).join("repo"); // sub/./repo
        let trailing_sep = PathBuf::from(format!(
            "{}{}",
            target.to_string_lossy(),
            std::path::MAIN_SEPARATOR
        ));
        let detour = sub.join("..").join("sub").join("repo"); // sub/../sub/repo
                                                              // R4: a spelling that dips into the target itself — `target/.git/..`
                                                              // resolves to `target`, so it must find the very same marker (the
                                                              // lexical parent of this spelling is `target/.git`, a trap the old
                                                              // marker DIRECTORY fell into).
        let via_dotgit = target.join(".git").join("..");
        for spelling in [&target, &dot, &trailing_sep, &detour, &via_dotgit] {
            let m = clone_incomplete_marker(spelling).expect("spelling has a parent");
            assert_eq!(
                m.file_name(),
                marker.file_name(),
                "{}: same marker file",
                spelling.display()
            );
            assert_eq!(
                m.parent().and_then(|p| p.canonicalize().ok()),
                sub.canonicalize().ok(),
                "{}: same marker directory",
                spelling.display()
            );
            assert!(m.exists(), "{}: must find the marker", spelling.display());
        }

        // The identity may not depend on the leaf existing either: once it
        // does, the same marker is still resolved.
        fs::create_dir(&target).unwrap();
        assert_eq!(
            clone_incomplete_marker(&target)
                .expect("target has a parent")
                .file_name(),
            marker.file_name()
        );
    }

    #[test]
    fn clone_marker_identity_distinguishes_different_folders() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("sub")).unwrap();
        fs::create_dir_all(tmp.path().join("other")).unwrap();
        let target = tmp.path().join("sub").join("repo");
        mark_clone_incomplete(&target).unwrap();
        let marker = clone_incomplete_marker(&target).unwrap();

        let other = tmp.path().join("other").join("repo");
        let other_marker = clone_incomplete_marker(&other).unwrap();
        assert_ne!(marker.file_name(), other_marker.file_name());
        assert!(
            !other_marker.exists(),
            "no collision with a different folder"
        );
    }

    #[test]
    fn clone_prep_refuses_a_leftover_marker_under_equivalent_spellings() {
        let tmp = TempDir::new().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let target = sub.join("repo"); // still missing: the leftover scenario
        mark_clone_incomplete(&target).unwrap();

        // The marker check runs before anything else, so no git is ever
        // spawned: with a bogus binary any spawn would surface as a
        // `Failed`, while every refusal below must be the marker's `Invalid`.
        let nogit = GitBinary::new(PathBuf::from("/definitely/not/git"));
        let dot = PathBuf::from(sub.join(".")).join("repo");
        let trailing_sep = PathBuf::from(format!(
            "{}{}",
            target.to_string_lossy(),
            std::path::MAIN_SEPARATOR
        ));
        let detour = sub.join("..").join("sub").join("repo");
        // R4: `target/.git/..` RESOLVES to `target` (whether `target/.git`
        // exists or not) while its lexical parent is `target/.git` — the old
        // marker DIRECTORY fell for that and the retry sailed past the
        // leftover. Every equivalent spelling must be refused, nothing bound.
        let via_dotgit = target.join(".git").join("..");
        for spelling in [&target, &dot, &trailing_sep, &detour, &via_dotgit] {
            let e = prepare_clone_target(
                &nogit,
                "https://github.com/owner/repo.git",
                CLONE_GH,
                spelling,
                "dev",
            )
            .unwrap_err();
            assert!(
                matches!(&e, CloneTargetError::Invalid(m) if m.contains("unfinished clone")),
                "{}: {e:?}",
                spelling.display()
            );
        }
        // The refusals deleted nothing and cloned nothing.
        assert!(clone_incomplete_marker(&target).unwrap().exists());
        assert!(!target.exists());

        // A genuinely different folder is unaffected by the leftover: its own
        // marker key differs, and the preparation reaches the clone step
        // (a `Failed` spawn against the bogus binary — not the marker's
        // `Invalid` refusal). Its failed attempt then leaves ITS OWN marker,
        // a different file from `target`'s leftover.
        let elsewhere = sub.join("elsewhere");
        let e = prepare_clone_target(
            &nogit,
            "https://github.com/owner/repo.git",
            CLONE_GH,
            &elsewhere,
            "dev",
        )
        .unwrap_err();
        assert!(
            matches!(e, CloneTargetError::Failed(_)),
            "a different folder must not trip the leftover marker: {e:?}"
        );
        assert_ne!(
            clone_incomplete_marker(&elsewhere)
                .expect("elsewhere has a parent")
                .file_name(),
            clone_incomplete_marker(&target).unwrap().file_name(),
            "no marker-key collision between different folders"
        );
    }

    /// Make `link` a directory alias for `original` (a real junction/symlink
    /// AT the target level). Windows: a symlink first (needs privileges),
    /// then a junction via `cmd /c mklink /J` (no privileges needed).
    /// `None` when the platform allows no alias: the caller skips the test
    /// gracefully instead of failing.
    fn make_dir_alias(original: &Path, link: &Path) -> Option<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(original, link).ok()
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(original, link).is_ok() {
                return Some(());
            }
            // `mklink` is a cmd builtin, so it must go through cmd /C.
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(original)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|_| ())
        }
    }

    #[test]
    fn clone_prep_refuses_a_leftover_marker_through_a_target_alias() {
        let tmp = TempDir::new().unwrap();
        let real_parent = tmp.path().join("real");
        let real = real_parent.join("repo");
        fs::create_dir_all(&real).unwrap();
        let alias_parent = tmp.path().join("work");
        fs::create_dir_all(&alias_parent).unwrap();
        let alias = alias_parent.join("repo");
        let Some(()) = make_dir_alias(&real, &alias) else {
            eprintln!("skipping: no directory alias could be created on this host");
            return;
        };

        // The leftover marker is created through the ALIAS: it must land
        // next to the REAL folder (the canonical parent), never next to the
        // alias spelling.
        mark_clone_incomplete(&alias).unwrap();
        let via_real = clone_incomplete_marker(&real).expect("real has a parent");
        assert!(
            via_real.exists(),
            "a marker written through the alias must be found at the real folder"
        );
        assert_eq!(
            clone_incomplete_marker(&alias)
                .expect("alias has a parent")
                .file_name(),
            via_real.file_name(),
            "alias and real spellings resolve the same marker"
        );

        // Refusing through the alias needs no git (the marker check runs
        // first) — the bogus binary would surface as `Failed`.
        let nogit = GitBinary::new(PathBuf::from("/definitely/not/git"));
        for spelling in [&alias, &real] {
            let e = prepare_clone_target(
                &nogit,
                "https://github.com/owner/repo.git",
                CLONE_GH,
                spelling,
                "dev",
            )
            .unwrap_err();
            assert!(
                matches!(&e, CloneTargetError::Invalid(m) if m.contains("unfinished clone")),
                "{}: {e:?}",
                spelling.display()
            );
        }
        // Nothing was bound or mutated by the refusals.
        assert!(via_real.exists());
        assert!(real.read_dir().expect("real is readable").next().is_none());

        // A genuinely different folder in the alias's parent is unaffected.
        let unrelated = alias_parent.join("unrelated");
        let e = prepare_clone_target(
            &nogit,
            "https://github.com/owner/repo.git",
            CLONE_GH,
            &unrelated,
            "dev",
        )
        .unwrap_err();
        assert!(
            matches!(e, CloneTargetError::Failed(_)),
            "an unrelated folder must not trip the alias's marker: {e:?}"
        );

        // Remove the alias itself (not its target) so TempDir cleanup is safe.
        let _ = fs::remove_dir(&alias);
    }

    #[test]
    fn clone_target_identity_reports_a_failing_canonicalization() {
        let tmp = TempDir::new().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let target = sub.join("repo"); // missing leaf: the walk stops at `sub`

        // Injected canonicalize that fails for the EXISTING ancestor: the
        // prefix must not be silently dropped (R4 — that left an empty,
        // unstable identity); the failure propagates and names the folder.
        let e = clone_target_identity_with(&target, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "locked",
            ))
        })
        .unwrap_err();
        assert!(e.contains("could not resolve"), "{e}");
        assert!(e.contains("sub"), "{e}");

        // The marker layer propagates the same failure rather than
        // inventing a key — driven through its own injected seam, since the
        // real filesystem canonicalizes this target just fine.
        assert!(clone_incomplete_marker_resolved_with(&target, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "locked",
            ))
        })
        .is_err());

        // Sanity: with the real canonicalize the same target resolves fine.
        assert!(clone_target_identity(&target).is_ok());
        assert!(clone_incomplete_marker_resolved(&target).is_ok());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_refuses_a_leftover_marker_over_a_valid_clone() {
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "dev", &[]);
        let url = remote.to_string_lossy().into_owned();
        let target = tmp.path().join("t");
        assert_eq!(
            prepare_clone_target(&gb(), &url, CLONE_GH, &target, "dev").unwrap(),
            ClonePrep::FreshClone { checked_out: true }
        );
        fake_github_origin(&target, CLONE_GH);

        // Without a marker this exact clone would bind as an ExistingClone;
        // with one on top (a clone whose checkout failed leaves exactly this
        // picture) the retry must still be refused — through an equivalent
        // spelling of the same folder as well.
        mark_clone_incomplete(&target).unwrap();
        let dot = PathBuf::from(tmp.path().join(".")).join("t");
        for spelling in [&target, &dot] {
            let e = prepare_clone_target(&gb(), &url, CLONE_GH, spelling, "dev").unwrap_err();
            assert!(
                matches!(&e, CloneTargetError::Invalid(m) if m.contains("unfinished clone")),
                "{}: {e:?}",
                spelling.display()
            );
        }
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn origin_url_of_worktree_root_bare_plain_and_linked_worktree() {
        let tmp = TempDir::new().unwrap();
        // Bare: no working tree at all.
        let bare = bare_remote(&tmp, "remote.git", "dev", &[]);
        assert!(origin_url_of_worktree_root(&gb(), &bare).is_err());
        // Not a git repository.
        let plain = tmp.path().join("plain");
        fs::create_dir(&plain).unwrap();
        assert!(origin_url_of_worktree_root(&gb(), &plain).is_err());
        // A linked worktree carries a `.git` file, not a folder.
        let clone_dir = tmp.path().join("clone");
        let url = bare.to_string_lossy().into_owned();
        prepare_clone_target(&gb(), &url, CLONE_GH, &clone_dir, "dev").unwrap();
        fake_github_origin(&clone_dir, CLONE_GH);
        assert_eq!(
            origin_url_of_worktree_root(&gb(), &clone_dir).unwrap(),
            "https://github.com/owner/repo.git"
        );
        let wt = tmp.path().join("wt");
        g(
            &clone_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                wt.to_str().unwrap(),
            ],
        );
        assert!(wt.join(".git").is_file());
        assert_eq!(
            origin_url_of_worktree_root(&gb(), &wt).unwrap(),
            "https://github.com/owner/repo.git"
        );
        // A clone with no origin at all is refused, not guessed.
        let no_origin = tmp.path().join("no-origin");
        prepare_clone_target(&gb(), &url, CLONE_GH, &no_origin, "dev").unwrap();
        g(&no_origin, &["remote", "remove", "origin"]);
        assert!(origin_url_of_worktree_root(&gb(), &no_origin).is_err());
    }

    #[cfg(unix)]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_prep_an_unreadable_folder_is_a_refusal() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let remote = bare_remote(&tmp, "remote.git", "dev", &[]);
        let url = remote.to_string_lossy().into_owned();
        let target = tmp.path().join("locked");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
        let e = prepare_clone_target(&gb(), &url, CLONE_GH, &target, "dev").unwrap_err();
        assert!(
            matches!(&e, CloneTargetError::Invalid(m) if m.contains("cannot be read")),
            "{e:?}"
        );
        // Restore so TempDir can clean up.
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn clone_leaves_no_credentials_in_the_error() {
        let tmp = TempDir::new().unwrap();
        // Nothing listens on port 9: a connection failure naming the URL.
        let e = clone_repo(
            &gb(),
            "http://user:supersecret@127.0.0.1:9/x.git",
            tmp.path(),
            &tmp.path().join("t"),
        )
        .unwrap_err();
        assert!(!e.message.contains("supersecret"), "{}", e.message);
        assert!(matches!(
            e.kind,
            NetErrorKind::Network | NetErrorKind::Timeout
        ));
    }

    #[test]
    fn clone_target_must_be_absolute() {
        let e = clone_repo(
            &gb(),
            "https://github.com/owner/repo.git",
            Path::new("/definitely/exists"),
            Path::new("relative/target"),
        )
        .unwrap_err();
        assert_eq!(e.kind, NetErrorKind::Other);
        assert!(e.message.contains("absolute"), "{}", e.message);
    }

    #[test]
    fn clone_prep_parent_must_exist() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("no/such/parent/t");
        let e = prepare_clone_target(
            &gb(),
            "https://github.com/owner/repo.git",
            CLONE_GH,
            &target,
            "dev",
        )
        .unwrap_err();
        assert!(
            matches!(&e, CloneTargetError::Invalid(m) if m.contains("parent folder")),
            "{e:?}"
        );
    }

    // ----- merge_or_abort ---------------------------------------------------

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_or_abort_merged_and_up_to_date() {
        let fx = fixture();
        let b = clone_b(&fx);
        // A adds a file remotely, B adds a different one locally -> real merge.
        commit_file(&fx.a, "from-a.txt", "a", "a side");
        g(&fx.a, &["push", "-q", "origin", "dev"]);
        commit_file(&b, "from-b.txt", "b", "b side");
        fetch(&gb(), &b, "origin").unwrap();
        assert_eq!(
            merge_or_abort(&gb(), &b, "origin/dev").unwrap(),
            MergeOutcome::Merged
        );
        assert!(b.join("from-a.txt").exists() && b.join("from-b.txt").exists());
        assert_eq!(
            g(&b, &["rev-list", "--parents", "-n1", "HEAD"])
                .split(' ')
                .count(),
            3
        );
        assert_eq!(
            merge_or_abort(&gb(), &b, "origin/dev").unwrap(),
            MergeOutcome::UpToDate
        );
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_or_abort_conflict_restores_head() {
        let fx = fixture();
        let b = clone_b(&fx);
        commit_file(&fx.a, "clash.txt", "from a\n", "a clash");
        commit_file(&fx.a, "other-a.txt", "x\n", "a other");
        g(&fx.a, &["push", "-q", "origin", "dev"]);
        commit_file(&b, "clash.txt", "from b\n", "b clash");
        fetch(&gb(), &b, "origin").unwrap();
        let head = g(&b, &["rev-parse", "HEAD"]);

        let r = merge_or_abort(&gb(), &b, "origin/dev").unwrap();
        assert_eq!(
            r,
            MergeOutcome::Conflict {
                files: vec!["clash.txt".to_string()]
            }
        );
        assert_eq!(g(&b, &["rev-parse", "HEAD"]), head);
        assert!(!b.join(".git/MERGE_HEAD").exists());
        assert_eq!(git_ops::detect_repo_state(&b), RepoState::Clean);
        assert_eq!(fs::read_to_string(b.join("clash.txt")).unwrap(), "from b\n");
        assert_eq!(g(&b, &["status", "--porcelain"]), "");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_or_abort_refuses_mid_merge() {
        let fx = fixture();
        fs::write(fx.a.join(".git/MERGE_HEAD"), "deadbeef\n").unwrap();
        let e = merge_or_abort(&gb(), &fx.a, "shared").unwrap_err();
        assert!(e.contains("middle of a merge"), "{e}");
        let e = merge_ff_only(&gb(), &fx.a, "shared").unwrap_err();
        assert!(e.contains("middle of a merge"), "{e}");
    }

    // ----- merge_or_abort_msg (T-000248) -----------------------------------

    /// Two clones diverging on different files: the merge gets the caller's
    /// message and participant trailer verbatim.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_or_abort_msg_lands_the_custom_message_and_trailer() {
        let fx = fixture();
        let b = clone_b(&fx);
        commit_file(&fx.a, "from-a.txt", "a", "a side");
        g(&fx.a, &["push", "-q", "origin", "dev"]);
        commit_file(&b, "from-b.txt", "b", "b side");
        fetch(&gb(), &b, "origin").unwrap();
        let r = merge_or_abort_msg(
            &gb(),
            &b,
            "origin/dev",
            Some("merge origin/dev\n\nSDH-Participant: helper"),
            Some("dev"),
        )
        .unwrap();
        assert_eq!(r, MergeAttempt::Merged);
        let body = g(&b, &["log", "-1", "--format=%B"]);
        assert!(
            body.contains("merge origin/dev") && body.contains("SDH-Participant: helper"),
            "{body}"
        );
    }

    /// `expected_branch` is the race guard: the checkout moved since the
    /// caller looked -> refuse, never merge the wrong upstream in.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_or_abort_msg_refuses_a_moved_checkout() {
        let fx = fixture();
        // `a` is on `dev`; the caller last saw `shared`.
        let r = merge_or_abort_msg(&gb(), &fx.a, "shared", None, Some("shared")).unwrap();
        match r {
            MergeAttempt::Failed { reason, restore } => {
                assert!(reason.contains("changed"), "{reason}");
                assert_eq!(restore, RestoreState::Untouched);
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// Hostile user config must not rewrite the contract: `merge.ff=only`
    /// would fail a diverged merge outright, `autoStash` would stash the
    /// tree, `mergeOptions=--no-commit` would leave it uncommitted. The
    /// explicit flags override all three.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_or_abort_msg_ignores_hostile_merge_config() {
        let fx = fixture();
        let b = clone_b(&fx);
        commit_file(&fx.a, "from-a.txt", "a", "a side");
        g(&fx.a, &["push", "-q", "origin", "dev"]);
        commit_file(&b, "from-b.txt", "b", "b side");
        fs::write(b.join("untracked.txt"), "keep me\n").unwrap();
        fetch(&gb(), &b, "origin").unwrap();
        g(&b, &["config", "merge.ff", "only"]);
        g(&b, &["config", "merge.autoStash", "true"]);
        g(&b, &["config", "branch.dev.mergeOptions", "--no-commit"]);
        let r = merge_or_abort_msg(&gb(), &b, "origin/dev", Some("m"), Some("dev")).unwrap();
        assert_eq!(r, MergeAttempt::Merged);
        assert_eq!(
            g(&b, &["rev-list", "--parents", "-n1", "HEAD"])
                .split(' ')
                .count(),
            3,
            "a real merge commit despite merge.ff=only"
        );
        // The merge committed (mergeOptions --no-commit lost) and the
        // untracked file survived un-stashed (autoStash lost).
        assert_eq!(repo_state(&gb(), &b).unwrap(), RepoState::Clean);
        assert_eq!(
            fs::read_to_string(b.join("untracked.txt")).unwrap(),
            "keep me\n"
        );
    }

    /// A commit hook refusing the merge commit is a FAILED attempt with a
    /// verified restore — never an empty Conflict and never a false Merged.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_or_abort_msg_reports_a_hook_refusal_as_failed_not_conflict() {
        let fx = fixture();
        let b = clone_b(&fx);
        commit_file(&fx.a, "from-a.txt", "a", "a side");
        g(&fx.a, &["push", "-q", "origin", "dev"]);
        commit_file(&b, "from-b.txt", "b", "b side");
        fetch(&gb(), &b, "origin").unwrap();
        let hook = b.join(".git/hooks/commit-msg");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let head = g(&b, &["rev-parse", "HEAD"]);
        let r = merge_or_abort_msg(&gb(), &b, "origin/dev", Some("m"), Some("dev")).unwrap();
        match r {
            MergeAttempt::Failed { reason, restore } => {
                assert!(!reason.is_empty());
                assert_eq!(restore, RestoreState::Restored);
            }
            MergeAttempt::Conflict { files } => {
                panic!("a hook refusal is not a textual conflict: {files:?}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(g(&b, &["rev-parse", "HEAD"]), head);
        assert!(!b.join(".git/MERGE_HEAD").exists());
        assert_eq!(repo_state(&gb(), &b).unwrap(), RepoState::Clean);
    }

    /// Detached HEAD and a planted mid-rebase marker are refused before any
    /// merge runs — never aborted-as-ours.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_or_abort_msg_refuses_detached_head_and_mid_rebase() {
        let fx = fixture();
        g(&fx.a, &["checkout", "-q", "--detach", "HEAD"]);
        let e = merge_or_abort_msg(&gb(), &fx.a, "shared", None, None).unwrap_err();
        assert!(e.contains("detached"), "{e}");
        g(&fx.a, &["checkout", "-q", "dev"]);
        fs::create_dir_all(fx.a.join(".git/rebase-merge")).unwrap();
        assert_eq!(repo_state(&gb(), &fx.a).unwrap(), RepoState::MidRebase);
        let e = merge_or_abort_msg(&gb(), &fx.a, "shared", None, Some("dev")).unwrap_err();
        assert!(e.contains("rebase"), "{e}");
    }

    // ----- review follow-ups (T-000217) -----------------------------------

    #[test]
    fn subcommand_skips_config_pairs_and_options() {
        assert_eq!(subcommand(&["fetch", "origin"]), "fetch");
        assert_eq!(
            subcommand(&[
                "-c",
                "http.lowSpeedLimit=1000",
                "-c",
                "a=b",
                "push",
                "--porcelain"
            ]),
            "push"
        );
        assert_eq!(subcommand::<&str>(&[]), "");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn timeout_kills_the_whole_process_tree() {
        let tmp = TempDir::new().unwrap();
        g(tmp.path(), &["init", "-q"]);
        let hb = tmp.path().join("heartbeat");
        let hb_arg = hb.to_str().unwrap().replace(std::path::MAIN_SEPARATOR, "/");
        // A shell loop (a grandchild of git.exe) that bumps a counter file. It
        // stops by itself after ~15 s so a failing test cannot leak it.
        let alias = format!(
            "alias.loop=!i=0; while [ $i -lt 150 ]; do i=$((i+1)); echo $i > '{hb_arg}'; sleep 0.1; done"
        );
        let opts = RunOpts {
            env: &[],
            stdin: None,
            timeout: Duration::from_millis(2500),
        };
        let r = run_git(&gb(), tmp.path(), &["-c", alias.as_str(), "loop"], &opts);
        assert!(matches!(r, Err(RunError::Timeout { .. })), "{r:?}");
        assert!(hb.exists(), "the loop never started; test proves nothing");
        std::thread::sleep(Duration::from_millis(600));
        let first = fs::read_to_string(&hb).unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        let second = fs::read_to_string(&hb).unwrap();
        assert_eq!(first, second, "a process of the tree is still running");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn relative_repo_path_is_refused() {
        let e = rev_parse(&gb(), Path::new("some/relative/dir"), "HEAD").unwrap_err();
        assert!(e.contains("absolute"), "{e}");
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn update_ref_cas_does_not_follow_symbolic_refs() {
        let fx = fixture();
        let first = g(&fx.a, &["rev-parse", "shared"]);
        let second = commit_file(&fx.a, "n.txt", "1", "two");
        g(
            &fx.a,
            &["symbolic-ref", "refs/heads/sym", "refs/heads/shared"],
        );
        let moved = update_ref_cas(&gb(), &fx.a, "refs/heads/sym", &second, Some(&first)).unwrap();
        assert!(moved);
        // The target branch must not have been moved through the symref.
        assert_eq!(g(&fx.a, &["rev-parse", "refs/heads/shared"]), first);
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn branch_checked_out_in_another_worktree_is_refused() {
        let fx = fixture();
        let wt = fx._tmp.path().join("wt");
        g(
            &fx.a,
            &["worktree", "add", "-q", wt.to_str().unwrap(), "shared"],
        );
        let ch = [change("a.txt", Some("a"))];
        for name in ["shared", "Shared", "SHARED"] {
            let e =
                commit_files_to_branch(&gb(), &fx.a, name, &ch, "m", "H", "h@e.com").unwrap_err();
            assert!(e.contains("checked-out"), "{name}: {e}");
            let e = fast_forward_ref(&gb(), &fx.a, name, "dev").unwrap_err();
            assert!(e.contains("checked-out"), "{name}: {e}");
        }
        // from inside the linked worktree, the main checkout's branch is refused too
        let e = commit_files_to_branch(&gb(), &wt, "dev", &ch, "m", "H", "h@e.com").unwrap_err();
        assert!(e.contains("checked-out"), "{e}");
        // an unrelated branch still works
        g(&fx.a, &["branch", "free"]);
        let r = commit_files_to_branch(&gb(), &fx.a, "free", &ch, "m", "H", "h@e.com").unwrap();
        assert!(matches!(r, BranchCommit::Committed { .. }));
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn mid_merge_guard_works_in_a_linked_worktree() {
        let fx = fixture();
        let wt = fx._tmp.path().join("wt");
        g(
            &fx.a,
            &["worktree", "add", "-q", "-b", "other", wt.to_str().unwrap()],
        );
        assert!(wt.join(".git").is_file(), "linked worktree has a .git file");
        assert_eq!(repo_state(&gb(), &wt).unwrap(), RepoState::Clean);
        let merge_head = g(&wt, &["rev-parse", "--git-path", "MERGE_HEAD"]);
        let merge_head = if Path::new(&merge_head).is_absolute() {
            PathBuf::from(merge_head)
        } else {
            wt.join(merge_head)
        };
        fs::write(&merge_head, "deadbeef\n").unwrap();
        assert_eq!(repo_state(&gb(), &wt).unwrap(), RepoState::MidMerge);
        let e = merge_or_abort(&gb(), &wt, "shared").unwrap_err();
        assert!(e.contains("middle of a merge"), "{e}");
        let e = merge_ff_only(&gb(), &wt, "shared").unwrap_err();
        assert!(e.contains("middle of a merge"), "{e}");
    }

    #[test]
    fn a_deleted_worktree_does_not_hide_the_other_checkouts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("main");
        std::fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| run_ok(&gb(), &root, args).map(|_| ()).unwrap();
        git(&["init", "-qb", "dev"]);
        let user = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
        git(&[&user[..], &["commit", "-qm", "init", "--allow-empty"]].concat());
        let gone = tmp.path().join("gone");
        git(&["worktree", "add", "-q", "--detach", gone.to_str().unwrap()]);
        std::fs::remove_dir_all(&gone).unwrap();
        let checkout = |branch| transport::checkout(&gb(), &root, branch).unwrap();
        assert!(checkout("dev").is_some());
        assert!(checkout("feature").is_none());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn merge_or_abort_aborts_even_when_listing_conflicts_fails() {
        let fx = fixture();
        let b = clone_b(&fx);
        commit_file(&fx.a, "clash.txt", "from a\n", "a clash");
        g(&fx.a, &["push", "-q", "origin", "dev"]);
        commit_file(&b, "clash.txt", "from b\n", "b clash");
        fetch(&gb(), &b, "origin").unwrap();
        let head = g(&b, &["rev-parse", "HEAD"]);
        // `git diff` (the listing step) now fails; the merge itself does not use it.
        g(
            &b,
            &["config", "diff.orderFile", "/definitely/not/an/order/file"],
        );

        let e = merge_or_abort(&gb(), &b, "origin/dev").unwrap_err();
        assert!(e.contains("listing conflicted files"), "{e}");
        assert_eq!(g(&b, &["rev-parse", "HEAD"]), head);
        assert_eq!(repo_state(&gb(), &b).unwrap(), RepoState::Clean);
        assert!(!b.join(".git/MERGE_HEAD").exists());
    }

    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn commit_to_branch_normalises_crlf_like_git_add() {
        let fx = fixture();
        g(&fx.a, &["config", "core.autocrlf", "true"]);
        let r = commit_files_to_branch(
            &gb(),
            &fx.a,
            "shared",
            &[change("docs/todo.md", Some("a\r\nb\r\n"))],
            "m",
            "H",
            "h@e.com",
        )
        .unwrap();
        assert!(matches!(r, BranchCommit::Committed { .. }));
        let stored = show_file(&gb(), &fx.a, "shared", "docs/todo.md")
            .unwrap()
            .unwrap();
        assert_eq!(stored, b"a\nb\n");
        // ... exactly what `git add` would have stored for the same bytes.
        fs::create_dir_all(fx.a.join("docs")).unwrap();
        fs::write(fx.a.join("docs/other.md"), b"a\r\nb\r\n").unwrap();
        g(&fx.a, &["add", "docs/other.md"]);
        let added = g(&fx.a, &["rev-parse", ":docs/other.md"]);
        let ours = blob_sha_at(&gb(), &fx.a, "shared", "docs/todo.md")
            .unwrap()
            .unwrap();
        assert_eq!(added, ours);
    }
}

#[cfg(test)]
mod redirect_refusal_tests {
    use super::*;

    #[test]
    fn exact_user_policy_wins_without_password_or_endpoint_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        let git = git_ops::cached_git().unwrap();
        let endpoint = "https://reviewer@example.com/r'e=p.git";
        run_ok(&git, tmp.path(), &["init", "--bare", "-q"]).unwrap();
        run_ok(
            &git,
            tmp.path(),
            &[
                "config",
                "http.https://reviewer@example.com/r'e=p.git.followRedirects",
                "true",
            ],
        )
        .unwrap();
        let params = redirect_parameters("https://example.net/another.git\nhttps://reviewer:dummy-password@example.com/r'e=p.git");
        assert!(!params.to_string_lossy().contains("dummy-password"));
        let args = ["config", "--get-urlmatch", "http.followRedirects", endpoint];
        assert_eq!(
            stdout_text(&run_ok(&git, tmp.path(), &args).unwrap()),
            "true"
        );
        let result = run_ok_with(
            &git,
            tmp.path(),
            &args,
            &net_opts(&redirect_env(&params), LOCAL_TIMEOUT),
        )
        .unwrap();
        assert_eq!(stdout_text(&result), "false");
    }

    #[test]
    fn expired_network_deadline_never_calls_the_push_fence() {
        let tmp = tempfile::tempdir().unwrap();
        let git = git_ops::cached_git().unwrap();
        let (dispatched, err) = push_refs_checked_at_spawn_until(
            &git,
            tmp.path(),
            "origin",
            &[("HEAD", "dev", None)],
            &mut |_| panic!("expired push reached spawn"),
            Some(Instant::now()),
        )
        .unwrap_err();
        assert!(!dispatched);
        assert_eq!(err.kind, NetErrorKind::Timeout);
    }
}
