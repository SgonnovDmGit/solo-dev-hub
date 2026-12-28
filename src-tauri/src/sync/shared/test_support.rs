use super::*;
use std::fs;
use std::process::Command;
use tempfile::TempDir;

pub(in crate::sync) fn recognizes_transport_commit(
    git: &GitBinary,
    root: &Path,
    parent: &str,
    commit: &str,
) -> bool {
    commits_are_ours(git, root, commit, Some(parent), true, false).unwrap()
}

pub fn gb() -> GitBinary {
    GitBinary::new(PathBuf::from("git"))
}

pub fn g(dir: &Path, args: &[&str]) -> String {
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

/// `g` for commands expected to exit nonzero (a manual merge that
/// conflicts).
pub fn g_may_fail(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git invocation failed")
}

pub fn configure(dir: &Path) {
    g(dir, &["config", "user.email", "t@example.com"]);
    g(dir, &["config", "user.name", "T"]);
    g(dir, &["config", "core.autocrlf", "false"]);
    g(dir, &["config", "commit.gpgsign", "false"]);
}

pub fn write(dir: &Path, rel: &str, content: &str) {
    let p = dir.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, content).unwrap();
}

pub fn task(id: &str) -> String {
    format!("- [ ] {} | task {} | 1 | low | open | 2026-10-01\n", id, id)
}

pub fn todo(ids: &[&str]) -> String {
    let mut s = String::from("## v1.0.0 \u{2014} first\n\n");
    for id in ids {
        s.push_str(&task(id));
    }
    s
}

pub struct TwoInstalls {
    pub _tmp: TempDir,
    pub origin: PathBuf,
    pub main_dir: PathBuf,
    pub helper_dir: PathBuf,
    pub main_db: AppDb,
    pub helper_db: AppDb,
    pub main_repo: i64,
    pub helper_repo: i64,
    pub project_id: i64,
}

impl TwoInstalls {
    /// A file of a ref in the bare remote, `None` when absent.
    pub fn remote_file(&self, rev: &str, path: &str) -> Option<String> {
        let out = Command::new("git")
            .args(["show", &format!("{}:{}", rev, path)])
            .current_dir(&self.origin)
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn remote_rev(&self, rev: &str) -> Option<String> {
        let out = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", rev])
            .current_dir(&self.origin)
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn sync_main(&self) -> SharedOutcome {
        sync_once(&self.main_db)
    }

    pub fn sync_helper(&self) -> SharedOutcome {
        sync_once(&self.helper_db)
    }

    pub fn main_status(&self) -> Option<String> {
        self.main_db
            .get_shared_state(self.main_repo)
            .unwrap()
            .shared_status
    }

    pub fn main_status_detail(&self) -> Option<String> {
        self.main_db
            .get_shared_state(self.main_repo)
            .unwrap()
            .shared_status_detail
    }

    pub fn helper_status_detail(&self) -> Option<String> {
        self.helper_db
            .get_shared_state(self.helper_repo)
            .unwrap()
            .shared_status_detail
    }

    pub fn helper_status(&self) -> Option<String> {
        self.helper_db
            .get_shared_state(self.helper_repo)
            .unwrap()
            .shared_status
    }

    /// Owner switches sharing on and syncs once (structure pushed).
    pub fn enable_main(&self) {
        enable_shared_mode(&self.main_db, &gb(), self.main_repo, false).unwrap();
        self.sync_main();
    }

    /// Owner enabled sharing, the helper joined and the owner approved:
    /// the helper is a contributor with the band 500000, on `helper-dev`.
    /// Fast path: the request is made by hand, the approval publishes
    /// itself (T-000254), with one sync (the helper's) instead of the six
    /// of the full flow.
    pub fn make_participant(&self) {
        enable_shared_mode(&self.main_db, &gb(), self.main_repo, false).unwrap();
        write(
            &self.main_dir,
            ".sdh/requests/helper.json",
            "{\"login\":\"helper\",\"branch\":\"helper-dev\"}
",
        );
        approve_join_request(&self.main_db, Some(&gb()), self.main_repo, "helper").unwrap();
        self.sync_helper(); // contributor now
        self.catch_up_main();
    }

    /// The same state reached through real syncs of both installs.
    pub fn make_participant_via_syncs(&self) {
        self.enable_main();
        self.sync_helper(); // pending: the request lands in origin/dev
        self.sync_main(); // the request arrives
        approve_join_request(&self.main_db, Some(&gb()), self.main_repo, "helper").unwrap();
        self.sync_main(); // approval committed + pushed
        self.sync_helper(); // contributor now
        self.catch_up_main();
    }

    /// A contributor's first sync publishes `.sdh/app-versions/<login>.json`
    /// on dev: the owner's clone is a commit behind until it fetches. The
    /// fixture restores the old invariant so a raw push or a disable still
    /// fast-forwards instead of being refused.
    pub fn catch_up_main(&self) {
        g(&self.main_dir, &["fetch", "-q", "origin", "dev"]);
        g(&self.main_dir, &["merge", "-q", "--ff-only", "origin/dev"]);
    }
}

pub fn sync_once(db: &AppDb) -> SharedOutcome {
    let git = gb();
    let project = db
        .list_all_repos()
        .unwrap()
        .into_iter()
        .find_map(|r| r.project_id);
    run_phase_a(db, Some(&git), project).finish(db, Some(&git))
}

pub fn codes(out: &SharedOutcome) -> Vec<Code> {
    out.issues.iter().map(|i| i.code).collect()
}

pub fn two_installs() -> TwoInstalls {
    let tmp = TempDir::new().unwrap();
    let origin = tmp.path().join("origin.git");
    fs::create_dir(&origin).unwrap();
    g(&origin, &["init", "--bare", "-q"]);
    g(&origin, &["symbolic-ref", "HEAD", "refs/heads/dev"]);

    let main_dir = tmp.path().join("main");
    fs::create_dir(&main_dir).unwrap();
    g(&main_dir, &["init", "-q"]);
    g(&main_dir, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(&main_dir);
    g(
        &main_dir,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    write(&main_dir, "README.md", "hello\n");
    g(&main_dir, &["add", "."]);
    g(&main_dir, &["commit", "-q", "-m", "init"]);
    g(&main_dir, &["branch", "master"]);
    g(&main_dir, &["push", "-q", "origin", "dev", "master"]);

    let helper_dir = tmp.path().join("helper");
    g(
        tmp.path(),
        &[
            "clone",
            "-q",
            "--config",
            "core.autocrlf=false",
            "-b",
            "dev",
            origin.to_str().unwrap(),
            helper_dir.to_str().unwrap(),
        ],
    );
    configure(&helper_dir);
    g(&helper_dir, &["checkout", "-q", "-b", "helper-dev"]);

    let main_db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    main_db.set_setting("github_login", "Owner").unwrap();
    let project = main_db.create_project("Acme", None, "standard").unwrap();
    let main_repo = main_db
        .upsert_repository("Owner/api", None, None, None, None, None)
        .map(|r| main_db.bump_repo_id(r.id))
        .unwrap();
    main_db
        .set_repo_local_path(main_repo, Some(main_dir.to_str().unwrap()))
        .unwrap();
    main_db
        .assign_repository(main_repo, Some(project.id), Some("server"))
        .unwrap();
    main_db
        .set_autocommit_branch(main_repo, Some("dev"))
        .unwrap();

    let helper_db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    helper_db.set_setting("github_login", "helper").unwrap();
    let helper_repo = helper_db
        .upsert_repository("Owner/api", None, None, None, None, None)
        .map(|r| helper_db.bump_repo_id(r.id))
        .unwrap();
    helper_db
        .set_repo_local_path(helper_repo, Some(helper_dir.to_str().unwrap()))
        .unwrap();
    helper_db
        .set_autocommit_branch(helper_repo, Some("helper-dev"))
        .unwrap();

    TwoInstalls {
        _tmp: tmp,
        origin,
        main_dir,
        helper_dir,
        main_db,
        helper_db,
        main_repo,
        helper_repo,
        project_id: project.id,
    }
}
