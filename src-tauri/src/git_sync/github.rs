//! GitHub transport for shared sync. Only the disposable bare Git process
//! sees the application's credential; the user's config, helpers and hooks
//! are not in that process's repository.

use super::*;
use crate::db::AppDb;
use crate::models::Repository;
use crate::sync::topology::remote_req::rule_proposal_account_on;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub(crate) struct Authority {
    conn: Arc<Mutex<Connection>>,
    account: Option<(String, String)>,
    binding: Option<(i64, String)>,
    /// Only deletes `.sdh/`: allowed even while the repository is held.
    removal: bool,
}

pub(crate) fn for_repo(git: &GitBinary, db: &AppDb, repo: &Repository, login: &str) -> GitBinary {
    let mut git = with_account(git, db, login);
    if let Some(authority) = &mut git.1 {
        authority.binding = Some((repo.id, repo.github_name.clone().unwrap_or_default()));
    }
    git
}

pub(crate) fn with_account(git: &GitBinary, db: &AppDb, login: &str) -> GitBinary {
    if git.1.is_some() {
        return git.clone();
    }
    let account = crate::sync::topology::remote_req::rule_proposal_account(db)
        .filter(|(current, _)| current.eq_ignore_ascii_case(login));
    let mut git = git.clone();
    git.1 = Some(Authority {
        conn: db.conn.clone(),
        account,
        binding: None,
        removal: false,
    });
    git
}

/// For the one push a held repository still allows (T-000345).
pub(crate) fn for_removal(git: &GitBinary) -> GitBinary {
    let mut git = git.clone();
    if let Some(authority) = &mut git.1 {
        authority.removal = true;
    }
    git
}

/// T-000345: every push of a bound repository passes here. A structural push
/// goes to a store of its own and has proved its audience already.
pub(super) fn may_publish(git: &GitBinary) -> Result<(), NetError> {
    use crate::sync::shared::public_hold;
    let Some(authority) = git.1.as_ref().filter(|authority| !authority.removal) else {
        return Ok(());
    };
    let Some((_, github_name)) = &authority.binding else {
        return Ok(());
    };
    public_hold::await_first_answer(github_name);
    let conn = authority
        .conn
        .lock()
        .map_err(|_| invalid("cannot check the repository visibility"))?;
    match public_hold::held_on(&conn, github_name) {
        Ok(false) => Ok(()),
        Ok(true) => Err(invalid(format!(
            "{}SDH stopped publishing until the owner agrees",
            public_hold::HELD
        ))),
        Err(e) => Err(invalid(format!(
            "cannot check the repository visibility: {e}"
        ))),
    }
}

fn invalid(message: impl Into<String>) -> NetError {
    NetError {
        kind: NetErrorKind::Other,
        message: message.into(),
    }
}

fn missing_token() -> NetError {
    NetError {
        kind: NetErrorKind::Auth,
        message: "the GitHub credential in Solo Dev Hub is unavailable".into(),
    }
}

/// Every network function of `git_sync` picks its transport here. The app has
/// one: the SDH account bound in `Authority`. A caller that forgot to bind it
/// is refused instead of running under the system's Git login. Tests get
/// `Ok(false)`, the local transport of their fixtures, whatever is bound.
pub(super) fn authenticated(git: &GitBinary, operation: &str) -> Result<bool, NetError> {
    let authority = bound(git);
    #[cfg(test)]
    return seam::observe(operation, authority);
    #[cfg(not(test))]
    {
        let _ = operation;
        authority.map(|_| true)
    }
}

fn bound(git: &GitBinary) -> Result<&Authority, NetError> {
    git.1
        .as_ref()
        .ok_or_else(|| invalid("internal error: network call without a GitHub binding"))
}

/// Refuse before the caller leaves a durable trace of an attempt that the
/// current account cannot even start.
pub(super) fn ready(git: &GitBinary) -> Result<(), NetError> {
    let Some(auth) = &git.1 else {
        return authenticated(git, "ready").map(drop);
    };
    auth.account.as_ref().ok_or_else(missing_token)?;
    if cfg!(test) {
        return Ok(());
    }
    let conn = auth
        .conn
        .lock()
        .map_err(|_| invalid("cannot check the GitHub account"))?;
    auth.check(&conn, None).map_err(invalid)?;
    drop(conn);
    stored_pat().map(drop)
}

fn stored_pat() -> Result<String, NetError> {
    crate::keyring_store::get_pat()
        .ok()
        .flatten()
        .filter(|token| !token.is_empty())
        .ok_or_else(missing_token)
}

pub(crate) fn canonical_url(slug: &str) -> Result<String, NetError> {
    let (owner, name) = slug
        .split_once('/')
        .ok_or_else(|| invalid("invalid GitHub binding"))?;
    if owner.is_empty()
        || name.is_empty()
        || matches!(name, "." | "..")
        || !owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err(invalid("invalid GitHub binding"));
    }
    Ok(github_clone_url(slug))
}

fn assert_bound_origin(
    git: &GitBinary,
    root: &Path,
    slug: &str,
    deadline: Instant,
) -> Result<(), NetError> {
    for args in [
        &["remote", "get-url", "--all", "origin"][..],
        &["remote", "get-url", "--all", "--push", "origin"][..],
    ] {
        let out = run_ok_with(git, root, args, &budget(deadline, None))
            .map_err(|_| invalid("cannot resolve the bound origin"))?;
        let mut urls = std::str::from_utf8(&out.stdout)
            .map_err(|_| invalid("invalid bound origin"))?
            .lines();
        if !urls
            .next()
            .is_some_and(|url| git_ops::remote_matches_github(url, slug))
            || urls.next().is_some()
        {
            return Err(invalid(
                "origin does not match the single bound GitHub repository",
            ));
        }
    }
    Ok(())
}

impl Authority {
    fn check(&self, conn: &Connection, root: Option<&Path>) -> Result<(), String> {
        if self.account.is_none() || self.account != rule_proposal_account_on(conn) {
            return Err("GitHub account changed or is not configured in Solo Dev Hub".into());
        }
        if let Some(root) = root {
            let (id, slug) = self.binding.as_ref().ok_or("no bound GitHub repository")?;
            let matches: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM repositories \
                     WHERE id=?1 AND github_name=?2 COLLATE NOCASE AND local_path=?3)",
                    rusqlite::params![id, slug, root.to_string_lossy()],
                    |row| row.get(0),
                )
                .map_err(|_| "cannot check the GitHub repository binding")?;
            if !matches {
                return Err("GitHub repository binding changed before network operation".into());
            }
        }
        Ok(())
    }
}

fn budget(deadline: Instant, stdin: Option<&[u8]>) -> RunOpts<'_> {
    RunOpts {
        env: &[],
        stdin,
        timeout: deadline.saturating_duration_since(Instant::now()),
    }
}

fn isolate(cmd: &mut Command) {
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("GIT_") || upper.starts_with("GCM_") || upper == "SSLKEYLOGFILE" {
            cmd.env_remove(name);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never");
}

fn config_env(cmd: &mut Command, pairs: &[(&str, &str)]) {
    cmd.env("GIT_CONFIG_COUNT", pairs.len().to_string());
    for (i, (key, value)) in pairs.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), key)
            .env(format!("GIT_CONFIG_VALUE_{i}"), value);
    }
}

fn configure_network(cmd: &mut Command, url: &str, authorization: &str) {
    let header_key = format!("http.{url}.extraHeader");
    config_env(
        cmd,
        &[
            ("protocol.allow", "never"),
            ("protocol.https.allow", "always"),
            ("http.sslVerify", "true"),
            ("http.followRedirects", "false"),
            ("credential.helper", ""),
            ("fetch.recurseSubmodules", "false"),
            ("push.recurseSubmodules", "no"),
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            (header_key.as_str(), authorization),
        ],
    );
}

fn redact_output(out: &mut Output, pat: &str, encoded: &str) {
    for bytes in [&mut out.stderr, &mut out.stdout] {
        let text = String::from_utf8_lossy(bytes);
        if text.contains(pat) || text.contains(encoded) {
            *bytes = text
                .replace(pat, "[redacted]")
                .replace(encoded, "[redacted]")
                .into_bytes();
        }
    }
}

pub(super) fn scratch_command(
    git: &GitBinary,
    scratch: &Path,
    objects: Option<&Path>,
    args: &[&str],
    stdin: Option<&[u8]>,
    deadline: Instant,
) -> Result<Output, NetError> {
    let out = run_git_with_spawn(
        git,
        scratch,
        args,
        &budget(deadline, stdin),
        Some(&mut |cmd| {
            isolate(cmd);
            if let Some(objects) = objects {
                cmd.env("GIT_OBJECT_DIRECTORY", objects);
            }
            cmd.spawn().map_err(|e| e.to_string())
        }),
        Some(deadline),
    )
    .map_err(net_error_from_run)?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(net_error_from_output("isolated repository setup", &out))
    }
}

fn network_command(
    git: &GitBinary,
    auth: &Authority,
    scratch: &Path,
    objects: Option<&Path>,
    root: Option<&Path>,
    url: &str,
    args: &[String],
    mut at_spawn: Option<&mut PushSpawn<'_>>,
    deadline: Instant,
) -> Result<Output, NetError> {
    if cfg!(test) {
        return Err(invalid("tests never use the GitHub transport"));
    }
    let (login, _) = auth.account.as_ref().ok_or_else(missing_token)?;
    let pat = stored_pat()?;
    let encoded = STANDARD.encode(format!("{login}:{pat}"));
    let authorization = format!("Authorization: Basic {encoded}");
    let mut out = run_git_with_spawn(
        git,
        scratch,
        args,
        &budget(deadline, None),
        Some(&mut |cmd| {
            isolate(cmd);
            if let Some(objects) = objects {
                cmd.env("GIT_OBJECT_DIRECTORY", objects);
            }
            configure_network(cmd, url, &authorization);
            let conn = auth
                .conn
                .lock()
                .map_err(|_| "cannot check the GitHub account")?;
            auth.check(&conn, root)?;
            if let Some(spawn) = at_spawn.as_deref_mut() {
                // Caller-provided spawn fences recheck their own authority
                // under this same connection lock, so never nest the guards.
                drop(conn);
                spawn(cmd)
            } else {
                cmd.spawn().map_err(|e| e.to_string())
            }
        }),
        Some(deadline),
    )
    .map_err(net_error_from_run)?;
    redact_output(&mut out, &pat, &encoded);
    Ok(out)
}

type Refs = BTreeMap<String, String>;

const REF_SNAPSHOT: &[&str] = &[
    "for-each-ref",
    "--format=%(objectname) %(refname) %(symref)",
    "refs/heads",
    "refs/remotes/origin",
];

fn parse_refs(out: &Output) -> Result<Refs, NetError> {
    let mut refs = Refs::new();
    for line in std::str::from_utf8(&out.stdout)
        .map_err(|_| invalid("invalid ref snapshot"))?
        .lines()
    {
        let mut columns = line.splitn(3, ' ');
        let (Some(oid), Some(name), Some(symref)) =
            (columns.next(), columns.next(), columns.next())
        else {
            return Err(invalid("malformed ref snapshot"));
        };
        if !symref.is_empty() {
            if name == "refs/remotes/origin/HEAD" {
                continue;
            }
            return Err(invalid("unexpected symbolic shared ref"));
        }
        if !matches!(oid.len(), 40 | 64)
            || !oid.bytes().all(|b| b.is_ascii_hexdigit())
            || !(name.starts_with("refs/heads/") || name.starts_with("refs/remotes/origin/"))
            || name.bytes().any(|b| b.is_ascii_whitespace())
        {
            return Err(invalid("invalid shared ref"));
        }
        refs.insert(name.to_owned(), oid.to_owned());
    }
    Ok(refs)
}

fn tracking_updates(before: &Refs, after: &Refs) -> String {
    let tracking = |name: &str| name.starts_with("refs/remotes/origin/");
    let mut cmds = String::new();
    for (name, oid) in after.iter().filter(|(name, _)| tracking(name)) {
        match before.get(name) {
            Some(old) if old != oid => {
                cmds.push_str(&format!("option no-deref\nupdate {name} {oid} {old}\n"))
            }
            None => cmds.push_str(&format!("option no-deref\ncreate {name} {oid}\n")),
            _ => {}
        }
    }
    for (name, old) in before.iter().filter(|(name, _)| tracking(name)) {
        if !after.contains_key(name) {
            cmds.push_str(&format!("option no-deref\ndelete {name} {old}\n"));
        }
    }
    cmds
}

fn read_shallow(path: &Path) -> Result<Option<Vec<u8>>, NetError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(invalid("cannot read shallow history")),
    }
}

fn install_shallow(
    path: &Path,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
) -> Result<(), NetError> {
    if before == after {
        return Ok(());
    }
    let lock = path.with_extension("lock");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .map_err(|_| invalid("shallow history changed concurrently"))?;
    let tmp = tempfile::NamedTempFile::from_parts(
        file,
        tempfile::TempPath::try_from_path(lock)
            .map_err(|_| invalid("cannot lock shallow history"))?,
    );
    if read_shallow(path)?.as_deref() != before {
        return Err(invalid("shallow history changed concurrently"));
    }
    if let Some(bytes) = after {
        {
            let mut file = tmp.as_file();
            file.write_all(bytes)
                .map_err(|_| invalid("cannot write shallow history"))?;
        }
        tmp.persist(path)
            .map_err(|_| invalid("cannot install shallow history"))?;
    } else if before.is_some() {
        std::fs::remove_file(path).map_err(|_| invalid("cannot complete shallow history"))?;
    }
    Ok(())
}

/// Share only the object store with Git's disposable network checkout.
/// Mirror tracking refs back with a single CAS transaction, never a checkout,
/// and never swap in the disposable repository's config.
pub(super) fn run_repo(
    git: &GitBinary,
    root: &Path,
    remote: &str,
    args: &[String],
    at_spawn: Option<&mut PushSpawn<'_>>,
    deadline: Instant,
) -> Result<Output, NetError> {
    let auth = bound(git)?;
    if remote != "origin" {
        return Err(invalid(
            "a shared GitHub operation must use the bound origin",
        ));
    }
    let (_, slug) = auth
        .binding
        .as_ref()
        .ok_or_else(|| invalid("no bound GitHub repository"))?;
    let url = canonical_url(slug)?;
    assert_bound_origin(git, root, slug, deadline)?;
    if auth.account.is_none() {
        return Err(missing_token());
    }
    let format = run_ok_with(
        git,
        root,
        &["rev-parse", "--show-object-format"],
        &budget(deadline, None),
    )
    .map_err(invalid)?;
    let format = stdout_text(&format);
    if !matches!(format.as_str(), "sha1" | "sha256") {
        return Err(invalid("unknown Git object format"));
    }
    let paths = run_ok_with(
        git,
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
            "--git-path",
            "shallow",
        ],
        &budget(deadline, None),
    )
    .map_err(invalid)?;
    let paths = stdout_text(&paths);
    let (objects, shallow) = paths
        .split_once('\n')
        .ok_or_else(|| invalid("cannot locate Git object store"))?;
    let objects = Path::new(objects.trim_end_matches('\r'));
    let shallow = Path::new(shallow);
    if !objects.is_absolute() || !shallow.is_absolute() {
        return Err(invalid("Git object store must be absolute"));
    }
    let scratch =
        tempfile::tempdir().map_err(|_| invalid("cannot create an isolated Git directory"))?;
    let dir = scratch.path();
    let object_format = format!("--object-format={format}");
    scratch_command(
        git,
        dir,
        None,
        &["init", "--bare", "--template=", &object_format],
        None,
        deadline,
    )?;
    // Git marks a remote supplied only via command-scope config as not
    // configured. Persist the public URL/refspec in this disposable config,
    // never the credential.
    scratch_command(
        git,
        dir,
        None,
        &["remote", "add", "origin", &url],
        None,
        deadline,
    )?;
    let shallow_snapshot = read_shallow(shallow)?;
    if let Some(bytes) = &shallow_snapshot {
        std::fs::write(dir.join("shallow"), bytes)
            .map_err(|_| invalid("cannot stage shallow history"))?;
    }
    let before = parse_refs(
        &run_ok_with(git, root, REF_SNAPSHOT, &budget(deadline, None)).map_err(invalid)?,
    )?;
    if !before.is_empty() {
        let mut commands = String::new();
        for (name, oid) in &before {
            commands.push_str(&format!("create {name} {oid}\n"));
        }
        scratch_command(
            git,
            dir,
            Some(objects),
            &["update-ref", "--stdin"],
            Some(commands.as_bytes()),
            deadline,
        )?;
    }
    let out = network_command(
        git,
        auth,
        dir,
        Some(objects),
        Some(root),
        &url,
        args,
        at_spawn,
        deadline,
    )?;
    let command = subcommand(args);
    if out.status.success() || command == "push" {
        let conn = auth
            .conn
            .lock()
            .map_err(|_| invalid("cannot check the GitHub account"))?;
        auth.check(&conn, Some(root)).map_err(invalid)?;
    }
    if (command == "fetch" && out.status.success()) || command == "push" {
        // The authenticated subprocess has exited. Neither subsequent Git
        // invocation gets the token or its environment.
        let reconcile_by = Instant::now() + REVOCATION_OBSERVE_TIMEOUT;
        let after = parse_refs(&scratch_command(
            git,
            dir,
            Some(objects),
            REF_SNAPSHOT,
            None,
            reconcile_by,
        )?)?;
        let commands = tracking_updates(&before, &after);
        let new_shallow = read_shallow(&dir.join("shallow"))?;
        if !commands.is_empty() || new_shallow != shallow_snapshot {
            let conn = auth
                .conn
                .lock()
                .map_err(|_| invalid("cannot check the GitHub account"))?;
            auth.check(&conn, Some(root)).map_err(invalid)?;
            drop(conn);
            install_shallow(shallow, shallow_snapshot.as_deref(), new_shallow.as_deref())?;
            if !commands.is_empty() {
                run_ok_with(
                    git,
                    root,
                    &["update-ref", "--stdin"],
                    &budget(reconcile_by, Some(commands.as_bytes())),
                )
                .map_err(invalid)?;
            }
        }
    }
    Ok(out)
}

/// A fetch or push of one bare store that belongs to the caller, against the
/// canonical `url` as its `origin`.
pub(super) fn run_structural(
    git: &GitBinary,
    dir: &Path,
    url: &str,
    args: &[String],
    at_spawn: Option<&mut PushSpawn<'_>>,
    deadline: Instant,
) -> Result<Output, NetError> {
    let auth = bound(git)?;
    let slug = url
        .strip_prefix("https://github.com/")
        .and_then(|suffix| suffix.strip_suffix(".git"))
        .ok_or_else(|| invalid("invalid structural origin"))?;
    if canonical_url(slug)? != url {
        return Err(invalid("invalid structural origin"));
    }
    // The directory belongs to topology verification; initialize it without
    // user templates, even when it already contains a previous shallow tip.
    scratch_command(
        git,
        dir,
        None,
        &["init", "--bare", "--template="],
        None,
        deadline,
    )?;
    scratch_command(
        git,
        dir,
        None,
        &["config", "--local", "remote.origin.url", url],
        None,
        deadline,
    )?;
    let out = network_command(git, auth, dir, None, None, url, args, at_spawn, deadline)?;
    require_same_account(auth, &out)?;
    Ok(out)
}

fn require_same_account(auth: &Authority, out: &Output) -> Result<(), NetError> {
    if out.status.success() {
        let conn = auth
            .conn
            .lock()
            .map_err(|_| invalid("cannot check the GitHub account"))?;
        auth.check(&conn, None).map_err(invalid)?;
    }
    Ok(())
}

/// Run a `clone --no-checkout` of the bound repository. Files are left to a
/// second, ordinary Git process: this one does not see the user's settings.
pub(super) fn run_clone(
    git: &GitBinary,
    url: &str,
    args: &[String],
    deadline: Instant,
) -> Result<Output, NetError> {
    let auth = bound(git)?;
    let (_, slug) = auth
        .binding
        .as_ref()
        .ok_or_else(|| invalid("no bound GitHub repository"))?;
    if canonical_url(slug)? != url {
        return Err(invalid("clone URL is not the bound GitHub repository"));
    }
    // The target is absolute. An empty working directory keeps the config of
    // a repository around the target out of this process.
    let cwd =
        tempfile::tempdir().map_err(|_| invalid("cannot create an isolated Git directory"))?;
    let out = network_command(git, auth, cwd.path(), None, None, url, args, None, deadline)?;
    require_same_account(auth, &out)?;
    Ok(out)
}

/// What the fixtures can prove about the transport they never use: which
/// operations asked for it, for which repository and under which account.
#[cfg(test)]
pub(crate) mod seam {
    use super::*;
    use std::cell::RefCell;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Call {
        pub operation: String,
        /// `None`: no `Authority` at all.
        pub login: Option<String>,
        pub binding: Option<(i64, String)>,
    }

    thread_local! {
        static CALLS: RefCell<Option<Vec<Call>>> = const { RefCell::new(None) };
    }

    /// Record the calls `f` makes on this thread. While recording, a call that
    /// is unbound or has no account is refused exactly as it is in the app.
    pub(crate) fn record<T>(f: impl FnOnce() -> T) -> (T, Vec<Call>) {
        CALLS.with(|calls| assert!(calls.replace(Some(Vec::new())).is_none()));
        let result = f();
        (result, CALLS.with(|calls| calls.take().unwrap()))
    }

    pub(super) fn observe(
        operation: &str,
        authority: Result<&Authority, NetError>,
    ) -> Result<bool, NetError> {
        CALLS.with(|calls| {
            let mut calls = calls.borrow_mut();
            let Some(calls) = calls.as_mut() else {
                return Ok(false);
            };
            let auth = authority.as_ref().ok();
            let login = auth.and_then(|auth| auth.account.as_ref());
            calls.push(Call {
                operation: operation.into(),
                login: login.map(|(login, _)| login.clone()),
                binding: auth.and_then(|auth| auth.binding.clone()),
            });
            authority?.account.as_ref().ok_or_else(missing_token)?;
            Ok(false)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_uses_the_scoped_config_for_both_fetch_and_push() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitBinary::new("git".into());
        let deadline = Instant::now() + LOCAL_TIMEOUT;
        scratch_command(
            &git,
            dir.path(),
            None,
            &["init", "--bare", "--template="],
            None,
            deadline,
        )
        .unwrap();
        let url = canonical_url("Owner/private.repo").unwrap();
        scratch_command(
            &git,
            dir.path(),
            None,
            &["remote", "add", "origin", &url],
            None,
            deadline,
        )
        .unwrap();
        let token = "test-only-pat";
        let encoded = STANDARD.encode(format!("Owner:{token}"));
        let header = format!("Authorization: Basic {encoded}");
        for args in [
            vec!["remote", "get-url", "origin"],
            vec!["remote", "get-url", "--push", "--all", "origin"],
            vec!["config", "--get-urlmatch", "http.extraHeader", url.as_str()],
        ] {
            let mut cmd = git_ops::spawn_cmd(&git.0);
            cmd.current_dir(dir.path()).args(&args);
            isolate(&mut cmd);
            configure_network(&mut cmd, &url, &header);
            assert!(cmd
                .get_args()
                .all(|arg| !arg.to_string_lossy().contains(&encoded)));
            let mut output = cmd.output().unwrap();
            assert!(output.status.success());
            if args[0] == "remote" {
                assert_eq!(stdout_text(&output), url);
            } else {
                assert_eq!(stdout_text(&output), header);
                output.stderr = format!("{token} {encoded}").into_bytes();
                redact_output(&mut output, token, &encoded);
                for result in [&output.stdout, &output.stderr] {
                    assert!(!String::from_utf8_lossy(result).contains(token));
                    assert!(!String::from_utf8_lossy(result).contains(&encoded));
                }
            }
        }
        let config = std::fs::read_to_string(dir.path().join("config")).unwrap();
        assert!(config.contains(&url));
        assert!(!config.contains("extraHeader") && !config.contains(&encoded));
        assert!(canonical_url("Owner/private.repo?x=1").is_err());
        assert!(canonical_url("Owner/../other").is_err());
        // GitHub's managed enterprise logins carry an underscore.
        assert_eq!(
            canonical_url("name_corp/repo").unwrap(),
            "https://github.com/name_corp/repo.git"
        );
    }

    #[test]
    fn an_unbound_network_call_is_refused_before_any_process() {
        let git = GitBinary::new("sdh-no-such-git".into());
        let tmp = tempfile::tempdir().unwrap();
        let (root, target) = (tmp.path(), tmp.path().join("clone"));
        let deadline = Instant::now() + LOCAL_TIMEOUT;
        let url = canonical_url("Owner/repo").unwrap();
        let refs = [("HEAD", "dev", None)];
        let mut spawn =
            |_: &mut Command| -> Result<Child, String> { panic!("must not reach the spawn") };
        let (errors, calls) = seam::record(|| {
            let net = |e: NetError| {
                assert_eq!(
                    e.kind,
                    NetErrorKind::Other,
                    "not a reason to change the token"
                );
                e.message
            };
            [
                net(fetch(&git, root, "origin").unwrap_err()),
                net(fetch_shared_heads(&git, root).unwrap_err()),
                net(fetch_one_head_until(&git, root, "origin", "dev", deadline).unwrap_err()),
                net(deepen_enrolled_heads(&git, root, &["dev"]).unwrap_err()),
                fetch_structural_tip(&git, root, &url, "dev").unwrap_err(),
                deepen_structural_tip(&git, root, &url, "dev").unwrap_err(),
                net(push_branches(&git, root, "origin", &["dev"]).unwrap_err()),
                net(push_refs(&git, root, "origin", &[("HEAD", "dev")]).unwrap_err()),
                net(push_refs_checked(&git, root, "origin", &refs).unwrap_err()),
                net(push_refs_checked_atomic(&git, root, "origin", &refs).unwrap_err()),
                {
                    let (sent, e) = push_refs_checked_at_spawn(&git, root, &url, &refs, &mut spawn)
                        .unwrap_err();
                    assert!(!sent);
                    net(e)
                },
                net(clone_repo(&git, &url, root, &target).unwrap_err()),
            ]
        });
        for e in &errors {
            assert!(e.contains("network call without a GitHub binding"), "{e}");
        }
        assert_eq!(calls.len(), errors.len());
        assert!(calls
            .iter()
            .all(|c| c.login.is_none() && c.binding.is_none()));
        assert!(network_command(
            &git,
            &Authority {
                conn: Arc::new(Mutex::new(Connection::open_in_memory().unwrap())),
                account: Some(("owner".into(), String::new())),
                binding: None,
                removal: false,
            },
            root,
            None,
            None,
            &url,
            &[],
            None,
            deadline,
        )
        .is_err());
    }

    /// The two steps as the app runs them: an isolated `clone --no-checkout`,
    /// then a checkout that sees the user's settings.
    #[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
    #[test]
    fn isolated_clone_keeps_the_token_out_and_leaves_line_endings_to_the_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let git = GitBinary::new("git".into());
        let g = |dir: &Path, args: &[&str]| stdout_text(&run_ok(&git, dir, args).unwrap());
        let seed = tmp.path().join("seed");
        std::fs::create_dir(&seed).unwrap();
        g(&seed, &["init", "-q", "-b", "dev"]);
        std::fs::write(seed.join("a.txt"), "one\ntwo\n").unwrap();
        g(&seed, &["-c", "core.autocrlf=false", "add", "."]);
        g(
            &seed,
            &[
                "-c",
                "user.name=F",
                "-c",
                "user.email=f@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "seed",
            ],
        );
        let target = tmp.path().join("target");
        let args = [
            "clone",
            "--no-checkout",
            "--",
            seed.to_str().unwrap(),
            target.to_str().unwrap(),
        ];
        let key = "http.https://github.com/Owner/repo.git.extraHeader";
        let out = run_git_with_spawn(
            &git,
            tmp.path(),
            &args,
            &RunOpts::LOCAL,
            Some(&mut |cmd| {
                isolate(cmd);
                config_env(
                    cmd,
                    &[
                        ("credential.helper", ""),
                        (key, "Authorization: Basic test-only-secret"),
                    ],
                );
                cmd.spawn().map_err(|e| e.to_string())
            }),
            None,
        )
        .unwrap();
        assert!(out.status.success(), "{}", stderr_text(&out));
        let config = std::fs::read_to_string(target.join(".git/config")).unwrap();
        for leaked in ["test-only-secret", "extraHeader", "credential", "autocrlf"] {
            assert!(!config.contains(leaked), "{config}");
        }
        // Stands in for the user's own config, which the first step never saw.
        g(&target, &["config", "core.autocrlf", "true"]);
        assert!(checkout_remote_branch_if_present(&git, &target, "dev").unwrap());
        assert_eq!(g(&target, &["status", "--porcelain"]), "");
        assert_eq!(
            std::fs::read(target.join("a.txt")).unwrap(),
            b"one\r\ntwo\r\n"
        );
    }

    #[test]
    fn fetch_reconciliation_prunes_and_cannot_overwrite_a_concurrent_ref() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitBinary::new("git".into());
        let deadline = Instant::now() + LOCAL_TIMEOUT;
        scratch_command(
            &git,
            dir.path(),
            None,
            &["init", "--bare", "--template="],
            None,
            deadline,
        )
        .unwrap();
        let write_blob = |body: &[u8]| {
            stdout_text(
                &scratch_command(
                    &git,
                    dir.path(),
                    None,
                    &["hash-object", "-w", "--stdin"],
                    Some(body),
                    deadline,
                )
                .unwrap(),
            )
        };
        let old = write_blob(b"old");
        let new = write_blob(b"new");
        let dev = "refs/remotes/origin/dev";
        let opened = "refs/remotes/origin/Helper/dev";
        let removed = "refs/remotes/origin/removed";
        let refs = |revision: &str, extra: &str| {
            Refs::from([(dev.into(), revision.into()), (extra.into(), new.clone())])
        };
        let update = |commands: &str| {
            scratch_command(
                &git,
                dir.path(),
                None,
                &["update-ref", "--stdin"],
                Some(commands.as_bytes()),
                deadline,
            )
        };
        update(&format!("create {dev} {old}\ncreate {removed} {new}\n")).unwrap();
        let commands = tracking_updates(&refs(&old, removed), &refs(&new, opened));
        update(&format!("update {dev} {new} {old}\n")).unwrap();
        assert!(update(&commands).is_err());
        let read = || {
            parse_refs(
                &scratch_command(&git, dir.path(), None, REF_SNAPSHOT, None, deadline).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(read(), refs(&new, removed));
        update(&format!("update {dev} {old} {new}\n")).unwrap();
        update(&commands).unwrap();
        assert_eq!(read(), refs(&new, opened));
    }

    #[test]
    fn access_failures_do_not_mislabel_local_io_or_network_failures() {
        for message in [
            "remote: Invalid username or token. Password authentication is not supported",
            "fatal: unable to access 'https://github.com/Owner/repo/': The requested URL returned error: 403",
        ] {
            assert_eq!(classify_net_stderr(message), NetErrorKind::Auth);
        }
        assert_eq!(
            classify_net_stderr("fatal: could not resolve host: github.com"),
            NetErrorKind::Network
        );
        assert_eq!(
            classify_net_stderr("error: cannot lock ref: Permission denied"),
            NetErrorKind::Other
        );
        assert_eq!(
            classify_net_stderr("fatal: couldn't find remote ref refs/heads/dev"),
            NetErrorKind::Other
        );
        assert_eq!(
            classify_net_stderr("fatal: could not read Username: terminal prompts disabled\nremote: Repository not found."),
            NetErrorKind::Other
        );
    }
}
