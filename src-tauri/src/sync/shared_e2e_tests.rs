// F-000044 / T-000225: end-to-end scenarios of contributor mode.
//
// Two installs (an owner and a helper) on two clones of one bare remote, two
// in-memory databases, driven in one process through the entry points a user's
// actions reach and nothing else:
//
// * "sync"            = `run_project_sync_in` (phase A, skeleton writes,
//                       phase B), exactly what the sync button / timer runs;
// * "open the repo"   = `migrate_bugs_for_repo` + `sync_tasks_for_repo`, what
//                       opening the repo in the UI does (a repo the user has
//                       never opened has no database mirror to import into);
// * "+ Add bug"       = the body of `create_bug` (reconcile, band allocator,
//                       insert, event, regenerate);
// * "the local AI edits a file" / "the user edits todo.md" = a write in the
//                       working tree;
// * the buttons       = `enable_shared_mode`, `approve_join_request`,
//                       `merge_shared_upstream`, `disable_shared_mode`.
//
// Each test is one item of the Verification section of the spec
// (`docs/superpowers/specs/2026-10-19-v1.20.0-contributor-mode.md`).
//
// The remote carries an `update` hook that records (and refuses) any update of
// `master` / `main`, any ref deletion and any non-fast-forward update, so
// "nothing ever writes master / forces" is checked by the remote itself, and
// again by comparing ref snapshots.
//
// The merge driver is the app executable in production; here the executable is
// the test harness. `arm_driver` points the driver of a clone at the harness
// running `merge_driver_shim` (a test that, when called by git with the
// `sdh-shim` marker, performs `merge_driver::run_from_args` and exits with its
// code), through an `include` at the end of `.git/config`: the real `git merge`
// of the real driver code runs, only the executable differs. The product's
// registration of the driver is left untouched (it still writes its own value).

use super::edit_clocks;
use super::project_sync::{run_project_sync_in, run_project_sync_with_activation};
use super::shared::test_support::*;
use super::shared::*;
use super::shared_structure as ss;
use crate::db::AppDb;
use crate::models::{ActivityEvent, SyncIssueCode as Code, SyncResult, TimelineFilter};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

const ZERO: &str = "0000000000000000000000000000000000000000";

#[test]
fn focused_phase_does_not_wait_for_unrelated_owner_maintenance() {
    let db = AppDb::new(":memory:".into()).unwrap();
    db.set_setting("github_login", "owner").unwrap();
    let project = db.create_project("Info", None, "microservice").unwrap();
    let bind = |name: &str, root: &Path| {
        let repo = db
            .upsert_repository(name, None, None, None, None, None)
            .unwrap();
        let id = db.bump_repo_id(repo.id);
        db.set_repo_local_path(id, root.to_str()).unwrap();
        id
    };
    let info = TempDir::new().unwrap();
    let focus = bind("owner/info", info.path());
    db.assign_repository(focus, Some(project.id), Some("server"))
        .unwrap();
    fs::create_dir(info.path().join(".git")).unwrap();
    let other = TempDir::new().unwrap();
    fs::create_dir(other.path().join(".git")).unwrap();
    let unrelated = bind("owner/other", other.path());
    db.set_shared_mode(unrelated, true).unwrap();
    let guard = specs_policy_guard(unrelated);
    let busy = guard.lock().unwrap();
    let foreign = TempDir::new().unwrap();
    fs::create_dir(foreign.path().join(".git")).unwrap();
    let foreign_id = bind("elsewhere/other", foreign.path());
    db.set_shared_role(foreign_id, Some("contributor")).unwrap();
    let foreign_guard = specs_policy_guard(foreign_id);
    let foreign_busy = foreign_guard.lock().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let git = gb();
        run_phase_a_observed(
            &db,
            Some(&git),
            Some(project.id),
            Some(focus),
            true,
            &|_| {},
        );
        // Manual project sync has no focused repo but must not wait for
        // either of these other checkouts during portfolio discovery.
        run_phase_a_observed(&db, Some(&git), Some(project.id), None, true, &|_| {});
        tx.send(()).unwrap();
    });
    let completed = rx.recv_timeout(std::time::Duration::from_secs(3));
    drop(foreign_busy);
    drop(busy);
    worker.join().unwrap();
    completed.expect("unrelated checkout is still locked when the selected project finishes");
}

/// T-000327: below Git 2.38 shared repos are left alone with one notice per
/// sync, and nothing changes for the ordinary ones.
#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn an_old_git_skips_shared_repos_once_and_keeps_ordinary_ones_syncing() {
    let fx = two_installs();
    let db = &fx.main_db;
    let home = TempDir::new().unwrap();
    let plain = db.create_project("Plain", None, "standard").unwrap().id;
    let api = "docs/server-api/api.md";
    let repo = |name: &str, project: Option<i64>| {
        let dir = TempDir::new().unwrap();
        g(dir.path(), &["init", "-q"]);
        g(dir.path(), &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        configure(dir.path());
        g(dir.path(), &["commit", "-q", "--allow-empty", "-m", "init"]);
        write(dir.path(), api, "# api\n");
        let id = db
            .upsert_repository(name, None, None, None, None, None)
            .map(|r| db.bump_repo_id(r.id))
            .unwrap();
        db.set_repo_local_path(id, dir.path().to_str()).unwrap();
        db.assign_repository(id, project, project.map(|_| "tool"))
            .unwrap();
        db.set_autocommit_branch(id, Some("dev")).unwrap();
        (id, dir)
    };
    enable_shared_mode(db, &gb(), fx.main_repo, false).unwrap();
    write(&fx.main_dir, api, "# api\n");
    let (contributed, contributed_dir) = repo("Elsewhere/contributed", Some(fx.project_id));
    db.set_shared_role(contributed, Some("contributor"))
        .unwrap();
    let (refused, refused_dir) = repo("Elsewhere/refused", Some(fx.project_id));
    db.set_shared_status(refused, Some("shared_untrusted"))
        .unwrap();
    let (_, ordinary_dir) = repo("Owner/ordinary", Some(fx.project_id));
    let (_, clone_dir) = repo("Elsewhere/clone", Some(fx.project_id));
    let (_, plain_dir) = repo("Owner/plain", Some(plain));
    let committed = |dir: &Path| !g(dir, &["ls-files", "--", api]).is_empty();

    let _old = crate::git_ops::fixture_git_version("2.34.1");
    let sync = |project| run_project_sync_in(db, project, Some(home.path().into())).unwrap();
    let notices = |r: &SyncResult| {
        r.errors
            .iter()
            .filter(|i| i.code == Code::GitTooOld)
            .map(|i| i.detail.clone().unwrap())
            .collect::<Vec<_>>()
    };
    let head = g(&fx.main_dir, &["rev-parse", "HEAD"]);
    let first = sync(fx.project_id);
    assert_eq!(notices(&first), ["2.34.1"], "{:?}", first.errors);
    assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(fx.remote_rev("dev"), Some(head));
    for dir in [&fx.main_dir, contributed_dir.path(), refused_dir.path()] {
        assert!(!committed(dir), "{}", dir.display());
    }
    for dir in [&ordinary_dir, &clone_dir, &plain_dir] {
        assert!(committed(dir.path()), "{:?}", first.committed);
    }
    let unrelated = sync(plain);
    assert!(notices(&unrelated).is_empty(), "{:?}", unrelated.errors);

    // Leaving shared mode does not need the newer Git.
    disable_shared_mode(db, &gb(), fx.main_repo).unwrap();
    assert!(!is_shared_repo(db, fx.main_repo));
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn explicit_join_survives_failure_of_first_owner_fetch() {
    let mut w = World::new();
    w.auto_activate = false;
    w.owner_shares();
    let fx = &w.fx;
    let git = gb();
    let _writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
    let request = ".sdh/requests/helper.json";
    let local_origin = fx.origin.to_string_lossy();
    g(
        &fx.helper_dir,
        &["remote", "set-url", "origin", "./unavailable-origin"],
    );
    crate::sync::project_sync::probe_shared_repos_scope(
        &fx.helper_db,
        Some(w.helper_home.path().to_path_buf()),
        Some(fx.helper_repo),
    )
    .unwrap();
    assert!(fx.remote_file("dev", request).is_none());
    let import = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
    assert!(import.pending_join_probe.is_some());
    assert!(import.pending_join.is_none());
    g(
        &fx.helper_dir,
        &["remote", "set-url", "origin", &local_origin],
    );
    maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
    assert!(
        fx.remote_file("dev", request).is_some(),
        "restoring access publishes the saved request without another Sync"
    );
    assert_eq!(fx.helper_status().as_deref(), Some("pending_approval"));
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn info_recovers_in_maintenance_and_completes_the_card_sync_once() {
    use super::topology::{Part, Payload, Pointer, PATH, TEST_ORIGINS};

    let w = World::new();
    let fx = &w.fx;
    let git = gb();
    let db = &fx.helper_db;
    let id = fx.helper_repo;
    fx.main_db
        .update_project_type(fx.project_id, "microservice")
        .unwrap();
    fx.main_db
        .update_project(fx.project_id, "Info", None)
        .unwrap();
    configure_shared_mode(&fx.main_db, &git, fx.main_repo, true, true).unwrap();
    let branch = "helper/dev";
    g(&fx.helper_dir, &["branch", "-m", branch]);
    db.set_autocommit_branch(id, Some(branch)).unwrap();
    let mut structure = ss::build_structure(&fx.main_db, fx.main_repo, "Owner", None).unwrap();
    structure = ss::approve_request(
        &structure,
        &ss::JoinRequest {
            login: "helper".into(),
            branch: branch.into(),
        },
    )
    .unwrap();
    let uuid = uuid::Uuid::new_v4();
    structure.topology = Some(Pointer {
        format: 1,
        project_uuid: uuid,
        anchor: "owner/api".into(),
        dev_ref: "dev".into(),
    });
    let graph = Payload {
        format: 1,
        project_uuid: uuid,
        name: "Info".into(),
        project_type: "microservice".into(),
        parts: vec![Part {
            github: "owner/api".into(),
            role: "server".into(),
        }],
        routes: vec![],
        connections: vec![],
        handover: None,
    };
    write(
        &fx.main_dir,
        ss::STRUCTURE_REL_PATH,
        &ss::serialize_structure(&structure),
    );
    write(&fx.main_dir, PATH, &serde_json::to_string(&graph).unwrap());
    // Commit the owner's shared-mode ignore policy as well as the roster:
    // a clone with the original private .gitignore cannot send task files.
    write(
        &fx.main_dir,
        "docs/todo.md",
        &task_line("T-000001", "first", "open"),
    );
    g(
        &fx.main_dir,
        &[
            "add",
            "-f",
            "--",
            ".gitignore",
            "docs/todo.md",
            ss::STRUCTURE_REL_PATH,
            PATH,
        ],
    );
    g(&fx.main_dir, &["commit", "-qm", "already enrolled"]);
    g(
        &fx.main_dir,
        &["push", "-q", "origin", "dev", "HEAD:refs/heads/helper/dev"],
    );
    g(&fx.helper_dir, &["fetch", "-q", "origin"]);
    g(
        &fx.helper_dir,
        &["merge", "-q", "--ff-only", "origin/helper/dev"],
    );
    db.set_shared_role(id, Some("contributor")).unwrap();
    ss::pin_after_accept(db, id, &structure).unwrap();
    let _writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
    let helper = || maintain_chronology(db, &git, id);
    let owner = || maintain_chronology(&fx.main_db, &git, fx.main_repo);
    let home = || Some(w.helper_home.path().to_path_buf());
    let resume = || resume_verified_projects(db, id, home());
    let request = ".sdh/requests/helper.json";

    // First click cannot verify the independent anchor. No request or fake project.
    let deferred =
        crate::sync::project_sync::probe_shared_repos_scope(db, home(), Some(id)).unwrap();
    assert!(
        deferred
            .errors
            .iter()
            .any(|issue| issue.target.as_deref() == Some(PATH)
                && issue.code == crate::models::SyncIssueCode::SharedFetchFailed),
        "{deferred:?}"
    );
    assert!(db.get_repository(id).unwrap().project_id.is_none());
    assert!(ss::read_shared_import(db, id).first_project_sync.is_some());
    assert!(fx.remote_file("dev", request).is_none());
    TEST_ORIGINS.with(|urls| {
        urls.borrow_mut()
            .insert("owner/api".into(), fx.origin.to_string_lossy().into_owned())
    });
    helper();
    let recovered = db.get_repository(id).unwrap();
    let project = db
        .get_project(recovered.project_id.expect("background project"))
        .unwrap();
    assert_eq!(project.name, "Info");
    assert_eq!(project.project_type, "microservice");
    assert_eq!(recovered.role.as_deref(), Some("server"));
    assert!(!project.auto_sync_enabled);
    assert_eq!(structure.participants[0].band_start, 500_000);
    for _ in 0..4 {
        owner();
        helper();
        if maintenance_status(db, id).state == "verified"
            && maintenance_status(&fx.main_db, fx.main_repo).state == "verified"
        {
            break;
        }
    }
    assert!(fx
        .remote_file(branch, ".sdh/app-versions/helper.json")
        .is_some());
    let owner_status = maintenance_status(&fx.main_db, fx.main_repo);
    assert_eq!(owner_status.state, "verified", "{owner_status:?}");
    assert!(resume(), "one card click: {:?}", maintenance_status(db, id));
    assert!(ss::read_shared_import(db, id).first_project_sync.is_none());
    assert!(
        !resume(),
        "the same click cannot start another project sync"
    );
    assert!(fx.remote_file("dev", request).is_none());
    assert_eq!(
        db.list_projects().unwrap().len(),
        2,
        "only Scratch and Info"
    );
    assert_eq!(db.get_repository(id).unwrap().project_id, Some(project.id));
    append(
        &fx.helper_dir,
        "docs/todo.md",
        &task_line("T-500001", "from helper", "open"),
    );
    let sent = w.sync_helper();
    assert!(
        fx.remote_file(branch, "docs/todo.md")
            .unwrap()
            .contains("from helper"),
        "{sent:?}"
    );
    owner();
    assert!(w.owner_file("docs/todo.md").contains("from helper"));
    edit_line(&fx.main_dir, "docs/todo.md", "T-500001", |line| {
        line.replace("from helper", "from owner")
    });
    let sent = w.sync_owner();
    assert!(
        fx.remote_file("dev", "docs/todo.md")
            .unwrap()
            .contains("from owner"),
        "{sent:?}"
    );
    helper();
    assert!(w.helper_file("docs/todo.md").contains("from owner"));
    w.check_origin();
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn discovered_pending_helper_retries_without_a_local_project() {
    let mut w = World::new();
    w.auto_activate = false;
    let fx = &w.fx;
    let git = gb();
    fx.main_db
        .update_project_type(fx.project_id, "microservice")
        .unwrap();
    w.owner_shares();
    let mut structure: ss::ProjectStructure =
        serde_json::from_str(&fx.remote_file("dev", ss::STRUCTURE_REL_PATH).unwrap()).unwrap();
    structure.topology = Some(super::topology::Pointer {
        format: 1,
        project_uuid: uuid::Uuid::new_v4(),
        anchor: "owner/api".into(),
        dev_ref: "dev".into(),
    });
    write(
        &fx.main_dir,
        ss::STRUCTURE_REL_PATH,
        &ss::serialize_structure(&structure),
    );
    g(&fx.main_dir, &["add", "--", ss::STRUCTURE_REL_PATH]);
    g(&fx.main_dir, &["commit", "-qm", "publish topology pointer"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);

    let _writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
    maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
    assert_eq!(
        shared_role(&fx.helper_db, fx.helper_repo).as_deref(),
        Some("pending")
    );
    assert!(fx
        .helper_db
        .get_repository(fx.helper_repo)
        .unwrap()
        .project_id
        .is_none());
    write(&fx.helper_dir, "README.md", "staged private work\n");
    g(&fx.helper_dir, &["add", "--", "README.md"]);
    write(&fx.helper_dir, "README.md", "unstaged private work\n");
    let path = ".sdh/requests/helper.json";
    assert!(fx.remote_file("dev", path).is_none());

    let hook = fx.origin.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let probe = || {
        crate::sync::project_sync::probe_shared_repos_scope(
            &fx.helper_db,
            Some(w.helper_home.path().to_path_buf()),
            Some(fx.helper_repo),
        )
        .unwrap()
    };
    let refused = probe();
    assert!(
        refused
            .errors
            .iter()
            .any(|issue| issue.target.as_deref() == Some(".sdh/requests")),
        "the explicit probe must retry an already discovered helper: {refused:?}"
    );
    assert!(fx.remote_file("dev", path).is_none());
    assert_ne!(fx.helper_status().as_deref(), Some("pending_approval"));
    let queued = || ss::read_shared_import(&fx.helper_db, fx.helper_repo).pending_join;
    assert_eq!(queued().unwrap().request.branch, "helper-dev");
    // Changing away and back must not resurrect a failed click.
    set_autocommit_branch_guarded(&fx.helper_db, fx.helper_repo, Some("another/dev")).unwrap();
    set_autocommit_branch_guarded(&fx.helper_db, fx.helper_repo, Some("helper-dev")).unwrap();
    assert!(queued().is_none());
    assert!(ss::read_shared_import(&fx.helper_db, fx.helper_repo)
        .first_project_sync
        .is_none());
    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
    assert!(fx.remote_file("dev", path).is_none());
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    probe();
    assert!(queued().is_some());

    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    let before = fx.remote_rev("dev").unwrap();
    maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
    assert!(
        fx.remote_file("dev", path).is_some(),
        "a confirmed click must survive a failed push without another click"
    );
    assert_eq!(fx.helper_status().as_deref(), Some("pending_approval"));
    assert!(queued().is_none());
    let tip = fx.remote_rev("dev").unwrap();
    assert_eq!(g(&fx.origin, &["diff", "--name-only", &before, &tip]), path);
    assert!(probe().errors.is_empty());
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(tip.as_str()));
    assert_eq!(
        g(&fx.helper_dir, &["show", ":README.md"]),
        "staged private work"
    );
    assert_eq!(
        fs::read_to_string(fx.helper_dir.join("README.md")).unwrap(),
        "unstaged private work\n"
    );

    assert!(list_join_requests(&fx.main_db, Some(&git), fx.main_repo)
        .unwrap()
        .is_empty());
    let notifications = std::cell::Cell::new(0);
    let guard = specs_policy_guard(fx.main_repo);
    let busy = RefCell::new(Some(guard.lock().unwrap()));
    let resumed = std::cell::Cell::new(false);
    let started = std::time::Instant::now();
    with_recent_fetch(fx.main_repo, &fx.main_dir, || {
        crate::sync::project_sync::run_project_sync_pipeline(
            &fx.main_db,
            fx.project_id,
            Some(w.owner_home.path().to_path_buf()),
            false,
            Some(fx.main_repo),
            &|observation| match observation {
                super::ProjectSyncObservation::Stage(stage) => {
                    match stage {
                        super::ProjectSyncStage::WaitingForRepo => {
                            drop(busy.borrow_mut().take().expect("release the busy checkout"));
                        }
                        super::ProjectSyncStage::SharedRefs if busy.borrow().is_none() => {
                            resumed.set(true)
                        }
                        _ => {}
                    }
                    if matches!(stage, super::ProjectSyncStage::Docs) {
                        assert_eq!(notifications.get(), 1, "document sync has not started yet");
                    }
                    eprintln!("owner sync at {:?}: {:?}", stage, started.elapsed());
                }
                super::ProjectSyncObservation::OwnerFetched(id) => {
                    assert!(
                        resumed.get(),
                        "fetch follows a visible wait for the repository"
                    );
                    assert_eq!(id, fx.main_repo);
                    let seen = list_join_requests(&fx.main_db, Some(&git), id).unwrap();
                    assert_eq!(seen.len(), 1);
                    assert_eq!(seen[0].branch, "helper-dev");
                    notifications.set(notifications.get() + 1);
                    eprintln!("owner sees request after fetch: {:?}", started.elapsed());
                }
            },
        )
    })
    .unwrap();
    assert_eq!(notifications.get(), 1);
    eprintln!("full owner sync: {:?}", started.elapsed());

    // A topology projection need not assign a local project. The explicit
    // card probe must still fetch after maintenance has changed the role.
    let approved = ss::approve_request(
        &structure,
        &ss::JoinRequest {
            login: "helper".into(),
            branch: "helper-dev".into(),
        },
    )
    .unwrap();
    let commit = crate::git_sync::commit_files_onto_rev(
        &git,
        &fx.main_dir,
        &fx.remote_rev("dev").unwrap(),
        &[
            crate::git_sync::FileChange {
                rel_path: ss::STRUCTURE_REL_PATH.into(),
                content: Some(crate::git_sync::FileContent::Bytes(
                    ss::serialize_structure(&approved).into_bytes(),
                )),
            },
            crate::git_sync::FileChange {
                rel_path: path.into(),
                content: None,
            },
        ],
        "approve on owner branch",
        "Owner",
        "owner@example.org",
    )
    .unwrap()
    .unwrap();
    g(
        &fx.main_dir,
        &["push", "-q", "origin", &format!("{commit}:refs/heads/dev")],
    );
    assert_eq!(
        get_repo_structure(&fx.main_db, Some(&git), fx.main_repo).unwrap(),
        Some(approved.clone())
    );
    maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
    assert_eq!(
        shared_role(&fx.helper_db, fx.helper_repo).as_deref(),
        Some("contributor")
    );
    assert_ne!(fx.helper_status().as_deref(), Some("pending_approval"));
    assert_eq!(
        get_repo_structure(&fx.helper_db, Some(&git), fx.helper_repo).unwrap(),
        Some(approved)
    );
    let pass = probe_shared_candidates(&fx.helper_db, Some(&git), Some(fx.helper_repo));
    assert!(pass.has_pass(fx.helper_repo));
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn pending_helper_publishes_from_a_detached_checkout_without_touching_it() {
    let mut w = World::new();
    w.auto_activate = false;
    let fx = &w.fx;
    fx.main_db
        .update_project_type(fx.project_id, "microservice")
        .unwrap();
    w.owner_shares();
    g(&fx.helper_dir, &["checkout", "-q", "--detach"]);
    let head = g(&fx.helper_dir, &["rev-parse", "HEAD"]);
    let request = ".sdh/requests/helper.json";
    assert!(fx.remote_file("dev", request).is_none());

    let hook = fx.origin.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // The previous release could persist this status before a request landed.
    fx.helper_db
        .set_shared_status_with_detail(fx.helper_repo, Some("pending_approval"), None)
        .unwrap();
    let writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
    // Discovery on an unrelated project must not turn a stale status into consent.
    w.sync_helper();
    assert!(ss::read_shared_import(&fx.helper_db, fx.helper_repo)
        .pending_join
        .is_none());
    assert!(fx.remote_file("dev", request).is_none());

    let refused = crate::sync::project_sync::probe_shared_repos_scope(
        &fx.helper_db,
        Some(w.helper_home.path().to_path_buf()),
        Some(fx.helper_repo),
    )
    .unwrap();
    assert!(fx.remote_file("dev", request).is_none());
    assert_ne!(
        fx.helper_status().as_deref(),
        Some("pending_approval"),
        "{refused:?}"
    );
    assert!(
        refused
            .errors
            .iter()
            .any(|issue| issue.target.as_deref() == Some(".sdh/requests")),
        "{refused:?}"
    );
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "HEAD"]), head);
    assert!(g(&fx.helper_dir, &["branch", "--show-current"]).is_empty());

    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    maintain_chronology(&fx.helper_db, &gb(), fx.helper_repo);
    let published = fx.remote_file("dev", request);
    assert_eq!(
        published.is_some(),
        fx.helper_status().as_deref() == Some("pending_approval"),
        "the sender must not report a sent request before publication"
    );
    let request: ss::JoinRequest =
        serde_json::from_str(&published.expect("published request")).unwrap();
    assert_eq!(request.branch, "helper-dev");
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "HEAD"]), head);
    assert!(g(&fx.helper_dir, &["branch", "--show-current"]).is_empty());
    assert_eq!(fx.remote_rev("helper-dev"), None);
    drop(writer);

    w.sync_owner();
    let seen = list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo).unwrap();
    assert_eq!(seen, vec![request]);
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn published_helper_outbox_survives_an_unrelated_sender_checkout() {
    let w = World::new();
    w.join();
    let fx = &w.fx;
    let db = &fx.main_db;
    let root = fx._tmp.path().join("reader");
    fs::create_dir(&root).unwrap();
    let reader = db
        .insert_local_repository(
            root.to_str().unwrap(),
            "reader",
            Some(fx.project_id),
            Some("client"),
        )
        .unwrap();
    db.bump_repo_id(reader.id);
    let path = "docs/InOutBox/outbox/reader/REQ-299_snapshot.md";
    let dst = root.join("docs/InOutBox/inbox/api/REQ-299_snapshot.md");
    g(&fx.main_dir, &["switch", "-qc", "unrelated"]);
    write(&fx.main_dir, path, "local draft\n");
    let head = g(&fx.main_dir, &["rev-parse", "HEAD"]);
    let index = g(&fx.main_dir, &["write-tree"]);
    write(&fx.helper_dir, path, "published\n");
    for n in 291..298 {
        write(
            &fx.helper_dir,
            &format!("docs/InOutBox/outbox/reader/REQ-{n}_helper.md"),
            &format!("published {n}\n"),
        );
    }
    w.sync_helper();
    assert_eq!(
        fx.remote_file("helper-dev", path).as_deref(),
        Some("published\n")
    );
    let _writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
    let result = with_recent_fetch(fx.main_repo, &fx.main_dir, || w.sync_owner());
    assert!(
        !result
            .errors
            .iter()
            .any(|i| i.code == crate::models::SyncIssueCode::ManagedFileFailed),
        "{result:?}"
    );
    assert_eq!(
        fs::read_to_string(&dst).ok().as_deref(),
        Some("published\n"),
        "{result:?}"
    );
    assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(g(&fx.main_dir, &["write-tree"]), index);
    for n in 291..298 {
        let name = format!("REQ-{n}_helper.md");
        assert_eq!(
            fs::read_to_string(dst.with_file_name(&name)).unwrap(),
            format!("published {n}\n")
        );
        assert!(!fx.main_dir.join(path).with_file_name(&name).exists());
    }
    assert_eq!(
        fs::read_to_string(fx.main_dir.join(path)).unwrap(),
        "local draft\n"
    );
    let offline = fx._tmp.path().join("offline.git");
    fs::rename(&fx.origin, &offline).unwrap();
    let retry = run_project_sync_in(db, fx.project_id, Some(w.owner_home.path().into()));
    fs::rename(&offline, &fx.origin).unwrap();
    assert!(retry.is_ok(), "{retry:?}");
    assert_eq!(fs::read_to_string(&dst).unwrap(), "published\n");
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn own_new_req_and_reply_publish_before_exchange_in_one_sync() {
    let w = World::new();
    let fx = &w.fx;
    let db = &fx.main_db;
    let root = fx._tmp.path().join("reader");
    fs::create_dir(&root).unwrap();
    let reader = db
        .insert_local_repository(
            root.to_str().unwrap(),
            "reader",
            Some(fx.project_id),
            Some("client"),
        )
        .unwrap();
    db.bump_repo_id(reader.id);
    w.owner_shares();
    settle_fixture_history_recovery(&w);
    let _writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
    let path = "docs/InOutBox/outbox/reader/REQ-300_new.md";
    let received = "docs/InOutBox/inbox/api/REQ-300_new.md";
    let question = "docs/InOutBox/outbox/api/REQ-301_reverse.md";
    let copy = "docs/InOutBox/inbox/reader/REQ-301_reverse.md";
    write(&root, question, "question\n");
    let result = w.sync_owner();
    assert_eq!(
        fx.remote_file("dev", copy).as_deref(),
        Some("question\n"),
        "{result:?}"
    );
    let reply = "docs/InOutBox/inbox/reader/REQ-301_reverse.response.md";
    write(&fx.main_dir, path, "one click\n");
    write(&fx.main_dir, reply, "reply\n");
    let result = with_recent_fetch(fx.main_repo, &fx.main_dir, || w.sync_owner());
    assert_eq!(
        fx.remote_file("dev", path).as_deref(),
        Some("one click\n"),
        "{result:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join(received)).ok().as_deref(),
        Some("one click\n"),
        "{result:?}"
    );
    assert_eq!(
        fx.remote_file("dev", reply).as_deref(),
        Some("reply\n"),
        "{result:?}"
    );
    let back = root.join("docs/InOutBox/outbox/api/REQ-301_reverse.response.md");
    assert_eq!(
        fs::read_to_string(back).ok().as_deref(),
        Some("reply\n"),
        "{result:?}"
    );
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn two_shared_writers_deliver_question_and_answer_to_both_origins_in_one_pass_each() {
    let w = World::new();
    let api = &w.fx;
    let db = &api.main_db;
    let client = two_installs();
    let repo = db
        .upsert_repository("Owner/reader", None, None, None, None, None)
        .unwrap();
    let id = db.bump_repo_id(repo.id);
    db.set_repo_local_path(id, client.main_dir.to_str())
        .unwrap();
    db.assign_repository(id, Some(api.project_id), Some("client"))
        .unwrap();
    db.set_autocommit_branch(id, Some("dev")).unwrap();
    enable_shared_mode(db, &gb(), id, true).unwrap();
    w.owner_shares();
    arm_driver(&client.main_dir);
    // World bootstraps new repositories before the production writer can
    // require published chronology. Settle both before creating any REQ.
    settle_fixture_history_recovery(&w);
    g(&client.main_dir, &["fetch", "-q", "origin"]);
    g(
        &client.main_dir,
        &["merge", "-q", "--ff-only", "origin/dev"],
    );
    let _writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
    for side in [api, &client] {
        assert!(side
            .remote_file("dev", crate::sync::edit_clocks::PROTOCOL_PATH)
            .is_some());
        assert_eq!(
            Some(g(&side.main_dir, &["rev-parse", "HEAD"])),
            side.remote_rev("dev")
        );
    }
    let out = "docs/InOutBox/outbox/api/REQ-299_demo.md";
    let inbox = "docs/InOutBox/inbox/reader/REQ-299_demo.md";
    let response = "docs/InOutBox/inbox/reader/REQ-299_demo.response.md";
    let back = "docs/InOutBox/outbox/api/REQ-299_demo.response.md";
    let row = || {
        crate::commands::sync::project_requirements_for(db, api.project_id)
            .unwrap()
            .into_iter()
            .find(|r| r.filename == "REQ-299_demo.md")
            .unwrap()
    };
    for (question, answer) in [("revision A\n", "first\n"), ("revision B\n", "second\n")] {
        write(&client.main_dir, out, question);
        let sent = with_recent_fetch(id, &client.main_dir, || w.sync_owner());
        assert_eq!(
            client.remote_file("dev", out).as_deref(),
            Some(question),
            "{sent:?}"
        );
        assert_eq!(
            fs::read_to_string(api.main_dir.join(inbox)).ok().as_deref(),
            Some(question),
            "{sent:?}"
        );
        assert_eq!(
            api.remote_file("dev", inbox).as_deref(),
            Some(question),
            "{sent:?}"
        );
        let pending = row();
        assert_eq!(pending.status, "sent");
        assert!(pending.expected_revision.is_none());
        write(&api.main_dir, response, answer);
        if answer == "first\n" {
            append(&api.main_dir, ".gitignore", "\n.env\n/docs/InOutBox/\n");
            write(&api.main_dir, ".env", "local only\n");
            let blocked = w.sync_owner();
            assert!(
                !blocked
                    .errors
                    .iter()
                    .any(|e| e.code == crate::models::SyncIssueCode::AutocommitFailed),
                "{blocked:?}"
            );
            let proposal = blocked
                .errors
                .iter()
                .find_map(|e| e.ignore.as_ref()?.snapshot_id.as_deref())
                .unwrap_or_else(|| panic!("missing ignore proposal: {blocked:?}"));
            assert!(api.remote_file("dev", response).is_none());
            assert!(!client.main_dir.join(back).exists());
            assert!(
                fix_inoutbox_ignore(db, &gb(), api.main_repo, proposal)
                    .unwrap()
                    .changed
            );
        }
        let replied = with_recent_fetch(api.main_repo, &api.main_dir, || w.sync_owner());
        assert_eq!(
            api.remote_file("dev", response).as_deref(),
            Some(answer),
            "{replied:?}"
        );
        assert_eq!(
            fs::read_to_string(client.main_dir.join(back))
                .ok()
                .as_deref(),
            Some(answer),
            "{replied:?}"
        );
        assert_eq!(
            client.remote_file("dev", back).as_deref(),
            Some(answer),
            "{replied:?}"
        );
        assert!(api.remote_file("dev", ".env").is_none());
        let responded = row();
        assert_eq!(responded.status, "responded");
        assert!(responded.expected_revision.is_some());
    }
    let tips = [api.remote_rev("dev"), client.remote_rev("dev")];
    let settled = w.sync_owner();
    assert_eq!(
        [api.remote_rev("dev"), client.remote_rev("dev")],
        tips,
        "{settled:?}"
    );
    assert_eq!((settled.copied, settled.responses), (0, 0), "{settled:?}");
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn external_peer_retries_only_its_own_unpublished_replica() {
    let w = World::new();
    let fx = &w.fx;
    let db = &fx.main_db;
    let other = db.create_project("source", None, "standard").unwrap();
    let root = fx._tmp.path().join("source");
    fs::create_dir(&root).unwrap();
    let peer = db
        .insert_local_repository(
            root.to_str().unwrap(),
            "source",
            Some(other.id),
            Some("server"),
        )
        .unwrap();
    let peer = db.bump_repo_id(peer.id);
    db.add_peer_link(peer, fx.main_repo).unwrap();
    w.owner_shares();
    settle_fixture_history_recovery(&w);
    let _writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
    let sync = || run_project_sync_in(db, other.id, Some(w.owner_home.path().into())).unwrap();
    let target = "docs/InOutBox/inbox/source/REQ-130_retry.md";
    let unrelated = "docs/InOutBox/outbox/source/archive/REQ-129_old.md";
    write(
        &root,
        "docs/InOutBox/outbox/api/REQ-130_retry.md",
        "retry\n",
    );
    write(&fx.main_dir, unrelated, "not a message\n");
    let guard = specs_policy_guard(fx.main_repo);
    let busy = guard.lock().unwrap();
    let skipped = sync().busy;
    drop(busy);
    assert_eq!(
        skipped.iter().map(|b| b.id).collect::<Vec<_>>(),
        [fx.main_repo]
    );
    assert!(!fx.main_dir.join(target).exists());
    let deny = fx.origin.join("hooks/pre-receive");
    fs::write(&deny, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&deny, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let refused = sync();
    assert_eq!(
        fs::read_to_string(fx.main_dir.join(target)).unwrap(),
        "retry\n"
    );
    assert!(fx.remote_file("dev", target).is_none());
    assert!(
        refused
            .errors
            .iter()
            .any(|e| e.code == crate::models::SyncIssueCode::SharedPushFailed),
        "{refused:?}"
    );
    let paused = deny.with_extension("paused");
    fs::rename(&deny, &paused).unwrap();
    let retry = sync();
    assert_eq!(
        fx.remote_file("dev", target).as_deref(),
        Some("retry\n"),
        "{retry:?}"
    );
    assert!(fx.remote_file("dev", unrelated).is_none());
    assert_eq!(retry.copied, 0);
    let source = "docs/InOutBox/outbox/api/REQ-130_retry.md";
    fs::rename(&paused, &deny).unwrap();
    write(&root, source, "second\n");
    sync();
    assert_eq!(fx.remote_file("dev", target).as_deref(), Some("retry\n"));
    write(&root, source, "latest\n");
    fs::rename(&deny, &paused).unwrap();
    let updated = sync();
    assert_eq!(
        fx.remote_file("dev", target).as_deref(),
        Some("latest\n"),
        "{updated:?}"
    );
    fs::rename(&paused, &deny).unwrap();
    fs::remove_file(root.join(source)).unwrap();
    sync();
    assert!(!fx.main_dir.join(target).exists());
    assert_eq!(fx.remote_file("dev", target).as_deref(), Some("latest\n"));
    fs::rename(&deny, &paused).unwrap();
    let removed = sync();
    assert!(fx.remote_file("dev", target).is_none(), "{removed:?}");
    assert!(fx.remote_file("dev", unrelated).is_none());

    let pact = "docs/InOutBox/pact/api/PACT-012_retry.md";
    let replica = "docs/InOutBox/pact/source/PACT-012_retry.md";
    fs::rename(&paused, &deny).unwrap();
    write(&root, pact, "A\n");
    sync();
    assert_eq!(
        fs::read_to_string(fx.main_dir.join(replica)).unwrap(),
        "A\n"
    );
    assert!(fx.remote_file("dev", replica).is_none());
    write(&root, pact, "B\n");
    fs::rename(&deny, &paused).unwrap();
    let updated = sync();
    assert_eq!(
        fx.remote_file("dev", replica).as_deref(),
        Some("B\n"),
        "{updated:?}"
    );
    assert_eq!(fs::read_to_string(root.join(pact)).unwrap(), "B\n");

    // A receipt can remove both local copies before the neighbour rejects
    // its push. There is no second filesystem deletion to trigger a retry.
    g(&root, &["init", "-qb", "dev"]);
    configure(&root);
    write(&root, source, "reopen\n");
    // An ordinary sender ignores this lane. These are the author's
    // explicit commits, not automatic publication by SDH.
    g(&root, &["add", "-f", source]);
    g(&root, &["commit", "-qm", "open again"]);
    let sent = sync();
    assert_eq!(
        fx.remote_file("dev", target).as_deref(),
        Some("reopen\n"),
        "{sent:?}"
    );
    let marker = "docs/InOutBox/outbox/api/REQ-130_retry.impl.md";
    write(&root, marker, "");
    g(&root, &["add", "-f", marker]);
    g(
        &root,
        &[
            "commit",
            "-qm",
            "implemented",
            "--date",
            &format!("@{} +0000", chrono::Utc::now().timestamp() + 5),
        ],
    );
    fs::rename(&paused, &deny).unwrap();
    let denied = sync();
    assert!(!root.join(source).exists(), "{denied:?}");
    assert!(!fx.main_dir.join(target).exists(), "{denied:?}");
    assert!(fx.remote_file("dev", target).is_some());
    fs::rename(&deny, &paused).unwrap();
    let recovered = sync();
    assert!(fx.remote_file("dev", target).is_none(), "{recovered:?}");

    // The local host is outside the selected project, with another link
    // sharing the selected participant's canonical address.
    let third = db.create_project("third", None, "standard").unwrap();
    let folder = fx._tmp.path().join("third");
    fs::create_dir(&folder).unwrap();
    let repo = db
        .insert_local_repository(
            folder.to_str().unwrap(),
            "api",
            Some(third.id),
            Some("server"),
        )
        .unwrap();
    let third_id = db.bump_repo_id(repo.id);
    db.add_peer_link(peer, third_id).unwrap();
    let secret = "docs/InOutBox/outbox/api/NOTE-121_ambiguous.md";
    write(&root, secret, "ambiguous\n");
    w.sync_owner();
    assert!(!fx
        .main_dir
        .join("docs/InOutBox/inbox/source/NOTE-121_ambiguous.md")
        .exists());
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn parent_sync_publishes_local_req_to_the_connected_shared_microservice() {
    let w = World::new();
    let fx = &w.fx;
    let db = &fx.main_db;
    db.update_project_type(fx.project_id, "microservice")
        .unwrap();
    let parent = db.create_project("Parent", None, "standard").unwrap();
    db.connect_microservice(parent.id, fx.project_id).unwrap();
    let parent_root = fx._tmp.path().join("parent");
    fs::create_dir(&parent_root).unwrap();
    let repo = db
        .upsert_repository("Owner/parent", None, None, None, None, None)
        .unwrap();
    let repo = db.bump_repo_id(repo.id);
    db.assign_repository(repo, Some(parent.id), Some("server"))
        .unwrap();
    db.set_repo_local_path(repo, parent_root.to_str()).unwrap();
    w.owner_shares();
    settle_fixture_history_recovery(&w);
    let _writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));

    let name = "REQ-247_parent-to-microservice.md";
    let inbox = format!("docs/InOutBox/inbox/parent/{name}");
    let body = "Exact parent REQ\n";
    write(
        &parent_root,
        &format!("docs/InOutBox/outbox/api/{name}"),
        body,
    );
    assert!(fx.remote_file("dev", &inbox).is_none());
    let result = run_project_sync_with_activation(
        db,
        parent.id,
        Some(w.owner_home.path().to_path_buf()),
        false,
    )
    .unwrap();
    assert_eq!(fs::read_to_string(fx.main_dir.join(&inbox)).unwrap(), body);
    assert_eq!(
        fx.remote_file("dev", &inbox).as_deref(),
        Some(body),
        "{result:?}; status={}, local={}, remote={}, last commit={}",
        g(
            &fx.main_dir,
            &["status", "--short", "--ignored", "--", &inbox]
        ),
        g(&fx.main_dir, &["rev-parse", "HEAD"]),
        fx.remote_rev("dev").unwrap(),
        g(&fx.main_dir, &["log", "-1", "--format=%s", "--name-status"]),
    );
    w.check_origin();
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn contributor_parent_sync_updates_a_stale_service_checkout_and_delivers_once() {
    let w = World::new();
    let fx = &w.fx;
    fx.main_db
        .update_project_type(fx.project_id, "microservice")
        .unwrap();
    w.join();
    let git = gb();
    let sender = fx._tmp.path().join("parent");
    let reader = fx._tmp.path().join("parent-reader");
    fs::create_dir(&sender).unwrap();
    g(&sender, &["init", "-qb", "dev"]);
    configure(&sender);
    g(&sender, &["commit", "--allow-empty", "-qm", "parent"]);
    g(fx._tmp.path(), &["clone", "-q", "parent", "parent-reader"]);
    let connect = |db: &AppDb, service: i64, root: &Path| {
        let parent = db.create_project("Parent", None, "standard").unwrap();
        let repo = db
            .upsert_repository("Owner/parent", None, None, None, None, None)
            .unwrap();
        let id = db.bump_repo_id(repo.id);
        db.assign_repository(id, Some(parent.id), Some("server"))
            .unwrap();
        db.set_repo_local_path(id, root.to_str()).unwrap();
        db.connect_microservice(parent.id, service).unwrap();
        parent.id
    };
    let service = fx.helper_db.get_repository(fx.helper_repo).unwrap();
    let project = connect(&fx.helper_db, service.project_id.unwrap(), &sender);

    let prior = "docs/InOutBox/inbox/other/REQ-001_existing.md";
    write(&fx.main_dir, prior, "published while the helper was away\n");
    w.sync_owner();
    assert!(fx.remote_file("helper-dev", prior).is_some());
    assert!(!fx.helper_dir.join(prior).exists());
    connect(&fx.main_db, fx.project_id, &reader);

    let body = "One click, exact bytes\n";
    let inbox = "docs/InOutBox/inbox/parent/REQ-284_cross-project.md";
    write(
        &sender,
        "docs/InOutBox/outbox/api/REQ-284_cross-project.md",
        body,
    );
    let result = run_project_sync_in(
        &fx.helper_db,
        project,
        Some(w.helper_home.path().to_owned()),
    )
    .unwrap();
    assert!(fx.helper_dir.join(prior).exists(), "{result:?}");
    for branch in ["helper-dev", "dev"] {
        assert_eq!(
            fx.remote_file(branch, inbox).as_deref(),
            Some(body),
            "{branch}: {result:?}"
        );
    }
    maintain_chronology(&fx.main_db, &git, fx.main_repo);
    assert_eq!(fs::read_to_string(fx.main_dir.join(inbox)).unwrap(), body);
    w.check_origin();
}

// ---------------------------------------------------------------------------
// The merge-driver shim
// ---------------------------------------------------------------------------

/// Not a test of its own: git runs the harness with this test's name and the
/// `sdh-shim` marker as the merge driver of the e2e clones. Run normally (no
/// marker among the arguments) it does nothing.
#[test]
fn merge_driver_shim() {
    let args: Vec<String> = std::env::args().collect();
    // T-000260: `sdh-shim-flat` marks an inner recursive merge — the flat
    // driver `merge.sdhflat` git invokes for it (arm_driver points it here
    // too). Anything else shaped like an ordinary `--merge-driver` call.
    let Some((pos, flag)) = [
        ("sdh-shim", "--merge-driver"),
        ("sdh-shim-flat", "--merge-driver-flat"),
        ("sdh-shim-clocks", "--merge-driver-clocks"),
    ]
    .into_iter()
    .find_map(|(marker, flag)| args.iter().position(|s| s == marker).map(|i| (i, flag))) else {
        return;
    };
    let mut call = vec!["app".to_string(), flag.to_string()];
    call.extend(args[pos + 1..].iter().cloned());
    let code = crate::merge_driver::run_from_args(&call).unwrap_or(1);
    std::process::exit(code);
}

/// Make the clone merge with the shim. Idempotent. Needs the `[merge "sdh"]`
/// section the product registered to exist already (the include comes after it
/// and so wins); does nothing before that. The flat `sdhflat` driver of inner
/// recursive merges is redirected the same way (T-000260).
pub(super) fn arm_driver(dir: &Path) {
    let cfg = dir.join(".git").join("config");
    let text = fs::read_to_string(&cfg).unwrap();
    if text.contains("sdh-test-driver.config") || !text.contains("[merge \"sdh\"]") {
        return;
    }
    let exe = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");
    let driver = format!(
        "[merge \"sdh\"]\n\tdriver = \"{e}\" --exact --nocapture sync::shared_e2e_tests::merge_driver_shim -- sdh-shim %O %A %B %P %S %X %Y\n\
         [merge \"sdhflat\"]\n\tdriver = \"{e}\" --exact --nocapture sync::shared_e2e_tests::merge_driver_shim -- sdh-shim-flat %O %A %B %P\n\
         [merge \"sdhclocks\"]\n\tdriver = \"{e}\" --exact --nocapture sync::shared_e2e_tests::merge_driver_shim -- sdh-shim-clocks %O %A %B %P %S %X %Y\n",
        e = exe
    );
    fs::write(dir.join(".git").join("sdh-test-driver.config"), driver).unwrap();
    let mut new = text;
    if !new.ends_with('\n') {
        new.push('\n');
    }
    new.push_str("[include]\n\tpath = sdh-test-driver.config\n");
    fs::write(cfg, new).unwrap();
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn transport_preview_runs_the_driver_on_the_recipient_and_leaves_conflicts_untouched() {
    use crate::git_sync::transport::{merge_candidate, Candidate};
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    g(d, &["init", "-qb", "dev"]);
    configure(d);
    crate::merge_driver::register_merge_driver(&gb(), d).unwrap();
    arm_driver(d);
    write(d, ".gitattributes", "docs/todo.md merge=sdh\n");
    write(d, "docs/todo.md", &todo(&["T-000001"]));
    g(d, &["add", "."]);
    g(d, &["commit", "-qm", "base"]);
    let base = g(d, &["rev-parse", "HEAD"]);
    g(d, &["switch", "-qc", "helper"]);
    write(d, "docs/todo.md", &todo(&["T-000001", "T-500001"]));
    write(d, "docs/api.md", "one\n");
    g(d, &["add", "docs"]);
    g(d, &["commit", "-qm", "local"]);
    let local = g(d, &["rev-parse", "HEAD"]);
    g(d, &["switch", "-qc", "incoming", &base]);
    write(d, "docs/todo.md", &todo(&["T-000001", "T-000002"]));
    g(d, &["commit", "-qam", "incoming"]);
    let remote = g(d, &["rev-parse", "HEAD"]);
    write(d, "docs/api.md", "two\n");
    g(d, &["add", "docs/api.md"]);
    g(d, &["commit", "-qm", "incompatible"]);
    let conflicting = g(d, &["rev-parse", "HEAD"]);
    g(d, &["switch", "-q", "dev"]);
    let preview = |oid: &str| {
        merge_candidate(
            &gb(),
            d,
            "helper",
            &local,
            oid,
            "transport",
            "sdh",
            "test@example.com",
            &[],
            &std::collections::BTreeSet::new(),
        )
        .unwrap()
    };
    let Candidate::Merged(join) = preview(&remote) else {
        panic!("driver did not resolve todo")
    };
    let result = g(d, &["show", &format!("{join}:docs/todo.md")]);
    assert!(
        result.contains("T-500001") && result.contains("T-000002"),
        "{result}"
    );
    let Candidate::Conflict { files, .. } = preview(&conflicting) else {
        panic!("hidden conflict")
    };
    assert_eq!(files, ["docs/api.md"]);
    assert_eq!(g(d, &["rev-parse", "HEAD"]), base);
    assert_eq!(g(d, &["rev-parse", "helper"]), local);
    assert_eq!(
        g(d, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

// ---------------------------------------------------------------------------
// The world
// ---------------------------------------------------------------------------

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn maintenance_bootstraps_with_autosync_off_without_publishing_worktree_files() {
    use crate::sync::edit_clocks::{
        parse_protocol, COMPACT_CHRONOLOGY_VERSION, RECOVERED_CHRONOLOGY_VERSION,
    };

    const PROTOCOL: &str = ".sdh/protocol.json";
    let w = World::new();
    let fx = &w.fx;
    let git = gb();
    fx.main_db
        .set_setting("auto_sync_enabled", "false")
        .unwrap();
    fx.main_db
        .set_project_auto_sync(fx.project_id, false)
        .unwrap();
    let owner = || maintain_chronology(&fx.main_db, &git, fx.main_repo);
    let helper = || maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
    let status = || maintenance_status(&fx.main_db, fx.main_repo);
    let before = fx.remote_rev("dev").unwrap();

    // A participant appearing first cannot publish from a local-only copy.
    assert!(
        !helper(),
        "waiting for enrollment does not invalidate the UI"
    );
    assert_eq!(
        maintenance_status(&fx.helper_db, fx.helper_repo).phase,
        "enrollment"
    );
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(before.as_str()));
    assert!(fx.remote_file("dev", PROTOCOL).is_none());
    let scheduled = || {
        maintenance_candidates(&fx.main_db)
            .iter()
            .any(|a| a.id == fx.main_repo)
    };
    assert!(!scheduled());

    configure_shared_mode(&fx.main_db, &git, fx.main_repo, true, false).unwrap();
    assert!(scheduled());
    assert!(fx.remote_file("dev", ss::STRUCTURE_REL_PATH).is_none());
    write(
        &fx.main_dir,
        "docs/ordinary-private.md",
        "not a maintenance input\n",
    );
    owner();
    assert!(fx.remote_file("dev", ss::STRUCTURE_REL_PATH).is_some());
    assert!(fx
        .remote_file("dev", ".sdh/app-versions/owner.json")
        .is_some());
    let remote_chronology = || {
        let marker = fx
            .remote_file("dev", PROTOCOL)
            .unwrap_or_else(|| panic!("{:?}", status()));
        parse_protocol(marker.as_bytes()).unwrap().chronology
    };
    assert_eq!(remote_chronology(), RECOVERED_CHRONOLOGY_VERSION);
    owner();
    assert_eq!(remote_chronology(), COMPACT_CHRONOLOGY_VERSION);
    owner();
    assert_eq!(status().state, "verified", "{:?}", status());
    assert!(
        !owner(),
        "unchanged verified data does not invalidate the UI"
    );
    let verified_tip = fx.remote_rev("dev").unwrap();
    let (commands, proofs) = fixture_maintenance_trace(&fx.main_db, &git, fx.main_repo);
    assert_eq!(
        commands,
        [vec![
            "-c",
            "http.lowSpeedLimit=1000",
            "-c",
            "http.lowSpeedTime=30",
            "fetch",
            "origin",
            "--prune",
            "--no-tags",
            "--refmap=",
            "+refs/heads/*:refs/remotes/origin/*",
        ]]
    );
    assert_eq!(
        proofs, 0,
        "unchanged verified tips do not start historical proof"
    );
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(verified_tip.as_str()));
    // New enrollment, using the normal explicit request/approval boundary.
    // Neither step may make a legacy snapshot travel with its metadata.
    let mut discovery = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
    discovery.last_probe_unix = Some(0); // next role-less probe interval
    ss::write_shared_import(&fx.helper_db, fx.helper_repo, &discovery).unwrap();
    helper();
    let helper_project = fx
        .helper_db
        .get_repository(fx.helper_repo)
        .unwrap()
        .project_id
        .unwrap();
    run_phase_a_with_chronology(&fx.helper_db, &git, helper_project)
        .finish(&fx.helper_db, Some(&git));
    let request = ".sdh/requests/helper.json";
    assert!(
        fx.remote_file("dev", request).is_none(),
        "automatic discovery does not submit an enrollment request"
    );
    {
        let _writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
        crate::sync::project_sync::probe_shared_repos_scope(
            &fx.helper_db,
            Some(w.helper_home.path().to_path_buf()),
            Some(fx.helper_repo),
        )
        .unwrap();
    }
    assert!(fx.remote_file("dev", request).is_some());
    assert_eq!(fx.helper_status().as_deref(), Some("pending_approval"));
    let attempt = maintenance_candidates(&fx.main_db)
        .into_iter()
        .find(|attempt| attempt.id == fx.main_repo)
        .unwrap();
    let received = std::cell::Cell::new(false);
    run_chronology_observed(&fx.main_db, &git, attempt, &|id| {
        assert_eq!(id, fx.main_repo);
        let requests = list_join_requests(&fx.main_db, Some(&git), id).unwrap();
        received.set(requests.iter().any(|r| r.login == "helper"));
    });
    assert!(
        received.get(),
        "an open owner card can read the fetched request"
    );
    let local_origin = fx.origin.to_string_lossy();
    g(
        &fx.main_dir,
        &["remote", "set-url", "origin", "./unavailable-origin"],
    );
    let pending = fixture_queue_chronology_approval(
        &fx.main_db,
        Some(&git),
        &fx.main_db.get_repository(fx.main_repo).unwrap(),
        &fx.main_dir,
        "owner",
        "helper",
        Some("helper-dev"),
    )
    .unwrap();
    assert!(!pending.published);
    owner();
    assert_eq!(queued_join_approvals(&fx.main_db, fx.main_repo), ["helper"]);
    assert!(fx.remote_file("dev", request).is_some());
    g(
        &fx.main_dir,
        &["remote", "set-url", "origin", &local_origin],
    );
    let (commands, _) = fixture_maintenance_trace(&fx.main_db, &git, fx.main_repo);
    assert!(!commands.is_empty());
    assert!(
        fx.remote_file("helper-dev", PROTOCOL).is_some(),
        "{:?}",
        status()
    );
    assert!(fx.remote_file("dev", request).is_none());
    owner();
    assert!(ss::read_shared_import(&fx.main_db, fx.main_repo)
        .chronology_approvals
        .is_empty());
    helper();
    assert_eq!(
        shared_role(&fx.helper_db, fx.helper_repo).as_deref(),
        Some("contributor")
    );
    assert_ne!(fx.helper_status().as_deref(), Some("pending_approval"));
    let (_, changed_proofs) = fixture_maintenance_trace(&fx.main_db, &git, fx.main_repo);
    assert_eq!(
        changed_proofs, 1,
        "an enrolled writer's changed ref reopens proof"
    );
    assert_eq!(status().state, "verified", "{:?}", status());
    assert!(fx.remote_file("dev", "docs/ordinary-private.md").is_none());
    assert!(
        fx.remote_file("dev", "docs/done.md").is_none(),
        "no skeleton/mirror"
    );
    assert!(
        !fx.main_db
            .get_project(fx.project_id)
            .unwrap()
            .auto_sync_enabled
    );
    assert_eq!(
        fx.main_db
            .get_setting("auto_sync_enabled")
            .unwrap()
            .as_deref(),
        Some("false")
    );
    w.check_origin();
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn compact_chronology_waits_for_authoritative_writer_and_retries_atomic_ref_rejection() {
    use crate::git_sync::{commit_files_onto_rev, FileChange, FileContent};
    use crate::sync::autocommit::{SDH_COMMIT_EMAIL, SDH_COMMIT_NAME};
    use crate::sync::edit_clocks::{
        compact_ledger_path, encoded_ledger_path, ledger_path, parse_protocol, value_hash,
        ClockEntry, ClockLedger, FILE_KEY,
    };
    const PROTOCOL: &str = ".sdh/protocol.json";
    let w = World::new();
    let fx = &w.fx;
    let git = gb();
    let owner = |version| fixture_maintain_at_version(&fx.main_db, &git, fx.main_repo, version);
    let helper =
        |version| fixture_maintain_at_version(&fx.helper_db, &git, fx.helper_repo, version);
    let status = || maintenance_status(&fx.main_db, fx.main_repo);
    let a = &fx.main_dir;
    configure_shared_mode(&fx.main_db, &git, fx.main_repo, true, true).unwrap();
    write(
        a,
        ".sdh/requests/helper.json",
        r#"{"login":"helper","branch":"helper-dev"}"#,
    );
    approve_join_request(&fx.main_db, Some(&git), fx.main_repo, "helper").unwrap();
    g(&fx.helper_dir, &["push", "-q", "origin", "helper-dev"]);
    let path = format!("docs/InOutBox/outbox/neighbor/{}--.md", "f".repeat(42));
    let old = encoded_ledger_path(&path).unwrap();
    let new = compact_ledger_path(&path).unwrap();
    assert_eq!(old.len(), 180);
    write(a, &path, "remove me\n");
    g(a, &["add", "-f", &path]);
    g(
        a,
        &[
            "commit",
            "-qm",
            "add artifact",
            "--date=2026-01-01T00:00:00Z",
            "--",
            &path,
        ],
    );
    g(a, &["rm", "-q", "--", &path]);
    g(
        a,
        &[
            "commit",
            "-qm",
            "remove artifact",
            "--date=2026-01-02T00:00:00Z",
            "--",
            &path,
        ],
    );
    g(a, &["push", "-q", "origin", "dev"]);
    owner("1.25.2");
    helper("1.25.2"); // discovery
    helper("1.25.2"); // authoritative declaration
    owner("1.25.2"); // initial v2
    owner("1.25.2"); // adopt
    let old_protocol = || {
        let text = fx.remote_file("dev", PROTOCOL).unwrap_or_else(|| {
            panic!(
                "owner {:?}; helper {:?}",
                status(),
                maintenance_status(&fx.helper_db, fx.helper_repo),
            )
        });
        parse_protocol(text.as_bytes()).unwrap()
    };
    let v2 = old_protocol();
    assert_eq!(v2.chronology, 2, "{:?}", status());
    let before = fx.remote_file("dev", &old).unwrap();
    let old_ledger = ClockLedger::parse_at(before.as_bytes(), &old).unwrap();
    assert!(old_ledger.entries[FILE_KEY].del);

    #[cfg(windows)]
    let incomplete = {
        let deep = fx._tmp.path().join("d".repeat(90));
        fs::create_dir(&deep).unwrap();
        let root = deep.join("late-owner");
        let out = Command::new("git")
            .args(["-c", "core.longpaths=false", "clone", "-qb", "dev"])
            .arg(&fx.origin)
            .arg(&root)
            .output()
            .unwrap();
        let detail = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && detail.contains("Filename too long"),
            "{detail}"
        );
        assert!(
            !root.join(".git/index").exists(),
            "baseline must leave no index"
        );
        g(&root, &["config", "core.longpaths", "false"]);
        write(&root, "unrelated-local.txt", "retain me\n");
        root
    };

    // A newer mirror on the wrong branch cannot clear the helper's gate.
    write(
        a,
        ".sdh/app-versions/helper.json",
        "{\"app_version\":\"1.25.3\"}\n",
    );
    g(a, &["add", "-f", ".sdh/app-versions/helper.json"]);
    g(a, &["commit", "-qm", "mirror the helper declaration"]);
    g(a, &["push", "-q", "origin", "dev"]);
    owner("1.25.3");
    assert_eq!(old_protocol(), v2);
    assert_eq!(status().state, "verified", "{:?}", status());
    assert!(fx.remote_file("dev", &new).is_none());

    let notes = "docs/todo-notes.md";
    let v2_notes = ledger_path(notes);
    let v3_notes = compact_ledger_path(notes).unwrap();
    let write_v2_edit = |parent: &str, word: &str, time, source: &str| {
        let body = format!("{word}\n");
        let binding = value_hash(format!("{parent}:{notes}").as_bytes());
        let mut journal = ClockLedger::new(notes);
        let entry = ClockEntry {
            h: value_hash(body.as_bytes()),
            t: time,
            src: format!("{source}:{}", &binding[..16]),
            del: false,
        };
        journal.stamp(FILE_KEY, entry.clone());
        let set = |rel: &str, bytes: Vec<u8>| FileChange {
            rel_path: rel.into(),
            content: Some(FileContent::Bytes(bytes)),
        };
        let commit = commit_files_onto_rev(
            &git,
            a,
            parent,
            &[
                set(notes, body.into_bytes()),
                set(&v2_notes, journal.serialize().unwrap().into_bytes()),
            ],
            "chore(sdh-sync): sync shared files\n\nSDH-Participant: helper",
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )
        .unwrap()
        .unwrap();
        g(
            a,
            &[
                "push",
                "-q",
                "origin",
                &format!("{commit}:refs/heads/helper-dev"),
            ],
        );
        (commit, entry)
    };
    let helper_v2_tip = fx.remote_rev("helper-dev").unwrap();
    // The latter legacy stamp has a larger time and matches the text, but
    // was introduced *after* the original v2 evidence fence.
    let (accepted, writer_stamp) =
        write_v2_edit(&helper_v2_tip, "valid writer", 1_767_225_600, "w2");
    write_v2_edit(&accepted, "late legacy", 1_767_225_601, "w");
    owner("1.25.3"); // both v2 readers still verify and repair
    for branch in ["dev", "helper-dev"] {
        assert_eq!(
            fx.remote_file(branch, notes).as_deref(),
            Some("valid writer\n"),
            "{:?}",
            status()
        );
    }
    // Earlier owners clocked their own rule files. An address migration must
    // keep the existing tombstone only on the branch that contained it.
    let rule = "docs/sdh_skills/old-owner-rule.md";
    let rule_clock = ledger_path(rule);
    let mut rule_ledger = ClockLedger::new(rule);
    rule_ledger.stamp(
        FILE_KEY,
        ClockEntry {
            h: value_hash(b"removed rule"),
            t: 1_767_225_599,
            src: "old-owner".into(),
            del: true,
        },
    );
    // They clocked read receipts too. Nothing does now, so that journal has no
    // owner to convert it for: it goes away and the receipt stays.
    let receipt = "docs/InOutBox/outbox/neighbor/ANNOUNCE-001_news.md.ack/helper";
    let receipt_clock = ledger_path(receipt);
    let mut receipt_ledger = ClockLedger::new(receipt);
    receipt_ledger.stamp(
        FILE_KEY,
        ClockEntry {
            h: value_hash(b""),
            t: 1_767_225_599,
            src: "w:old-owner".into(),
            del: false,
        },
    );
    let owner_tip = fx.remote_rev("dev").unwrap();
    let put = |rel: &str, text: String| FileChange {
        rel_path: rel.into(),
        content: Some(FileContent::Bytes(text.into_bytes())),
    };
    let with_rule = commit_files_onto_rev(
        &git,
        a,
        &owner_tip,
        &[
            put(&rule_clock, rule_ledger.serialize().unwrap()),
            put(receipt, String::new()),
            put(&receipt_clock, receipt_ledger.serialize().unwrap()),
        ],
        "existing owner rule journal",
        "Fixture",
        "fixture@example.invalid",
    )
    .unwrap()
    .unwrap();
    g(
        a,
        &[
            "push",
            "-q",
            "origin",
            &format!("{with_rule}:refs/heads/dev"),
        ],
    );
    helper("1.25.3");
    let pins = w.origin_refs();
    let hook = fx.origin.join("hooks/update");
    let original_hook = fs::read_to_string(&hook).unwrap();
    fs::write(
        &hook,
        original_hook.replacen(
            "#!/bin/sh\n",
            "#!/bin/sh\n[ \"$1\" != refs/heads/helper-dev ] || exit 1\n",
            1,
        ),
    )
    .unwrap();
    owner("1.25.3");
    assert_eq!(
        w.origin_refs(),
        pins,
        "one rejection must leave both refs intact"
    );
    let rejection = status();
    assert!(
        rejection
            .detail
            .as_ref()
            .is_some_and(|detail| detail.contains("helper-dev") && detail.contains("hook declined")),
        "{rejection:?}"
    );
    assert_eq!(old_protocol(), v2);
    fs::write(&hook, original_hook).unwrap();

    // An old delivery of this install sits unpublished in the checkout when the
    // chronology moves on. It adds nothing, and an ordinary merge would leave
    // the transition off the owner's line.
    let ours = format!("--author={SDH_COMMIT_NAME} <{SDH_COMMIT_EMAIL}>");
    g(
        a,
        &["commit", "-q", "--allow-empty", "-m", "old delivery", &ours],
    );
    let old_delivery = g(a, &["rev-parse", "HEAD"]);
    owner("1.25.3"); // fresh fetch and atomic retry
    let compact = old_protocol();
    assert_eq!(compact.chronology, 3, "{:?}", status());
    assert_eq!(compact.activated_at, v2.activated_at);
    assert_eq!(compact.baseline_commit, v2.baseline_commit);
    for branch in ["dev", "helper-dev"] {
        let migrated_rule = fx.remote_file(branch, &compact_ledger_path(rule).unwrap());
        assert!(fx.remote_file(branch, &rule_clock).is_none());
        assert!(fx.remote_file(branch, &receipt_clock).is_none());
        assert_eq!(
            fx.remote_file(branch, receipt).as_deref(),
            (branch == "dev").then_some("")
        );
        if branch == "dev" {
            let ledger = ClockLedger::parse(migrated_rule.unwrap().as_bytes(), rule).unwrap();
            assert_eq!(ledger.entries, rule_ledger.entries);
        } else {
            assert!(migrated_rule.is_none());
        }
        assert!(fx.remote_file(branch, &old).is_none());
        let content = fx.remote_file(branch, &new).unwrap();
        let compact_ledger = ClockLedger::parse_at(content.as_bytes(), &new).unwrap();
        assert_eq!(compact_ledger.entries, old_ledger.entries);
        let notes_data = fx.remote_file(branch, &v3_notes).unwrap();
        let journal = ClockLedger::parse_at(notes_data.as_bytes(), &v3_notes).unwrap();
        assert_eq!(journal.entries[FILE_KEY], writer_stamp);
        assert!(fx.remote_file(branch, &v2_notes).is_none());
        assert!(fx.remote_file(branch, &path).is_none());
        let tip = fx.remote_rev(branch).unwrap();
        assert_eq!(
            g(a, &["rev-parse", &format!("{tip}^")]),
            pins[&format!("refs/heads/{branch}")]
        );
        assert_eq!(
            crate::git_sync::merge_attributes_at(&git, a, &tip, &[&new]).unwrap(),
            format!("{new}\0merge\0sdhclocks\0").as_bytes()
        );
    }
    let published = w.origin_refs();
    owner("1.25.3"); // maintenance adopts the checked FF
    helper("1.25.3");
    assert_eq!(status().state, "verified", "{:?}", status());
    assert_eq!(g(a, &["rev-parse", "HEAD"]), fx.remote_rev("dev").unwrap());
    let kept = format!("refs/sdh/replaced/dev/{old_delivery}");
    assert_eq!(g(a, &["rev-parse", &kept]), old_delivery);
    assert_eq!(
        g(&fx.helper_dir, &["rev-parse", "HEAD"]),
        fx.remote_rev("helper-dev").unwrap()
    );
    assert_eq!(w.origin_refs(), published);
    #[cfg(windows)]
    {
        use crate::git_sync::transport::install_current_old_tree;

        let head = g(&incomplete, &["rev-parse", "HEAD"]);
        let base = fx.remote_rev("master").unwrap();
        let target = fx.remote_rev("dev").unwrap();
        g(&incomplete, &["fetch", "-q", "origin", "dev"]);
        let still_incomplete = || {
            assert!(!incomplete.join(".git/index").exists());
            assert!(!incomplete.join(&old).try_exists().unwrap());
        };
        still_incomplete();
        g(&incomplete, &["branch", "main", &head]);
        g(&incomplete, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        assert!(
            install_current_old_tree(&git, &incomplete, "main", &head, &target)
                .unwrap_err()
                .contains("protected branch")
        );
        still_incomplete();
        g(&incomplete, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        assert!(!install_current_old_tree(&git, &incomplete, "dev", &head, &base).unwrap());
        still_incomplete();
        assert_eq!(g(&incomplete, &["rev-parse", "HEAD"]), head);

        fx.main_db
            .set_repo_local_path(fx.main_repo, Some(incomplete.to_str().unwrap()))
            .unwrap();
        owner("1.25.3"); // restart/bind an incomplete old checkout after publication
        assert_eq!(status().state, "verified", "{:?}", status());
        assert_eq!(
            g(&incomplete, &["rev-parse", "HEAD"]),
            fx.remote_rev("dev").unwrap()
        );
        assert_eq!(
            g(&incomplete, &["status", "--porcelain"]),
            "?? unrelated-local.txt"
        );
        assert_eq!(
            fs::read_to_string(incomplete.join("unrelated-local.txt")).unwrap(),
            "retain me\n"
        );
        assert_eq!(g(&incomplete, &["config", "core.longpaths"]), "false");
        assert!(incomplete.join(&new).is_file());
        let fresh = incomplete.parent().unwrap().join("fresh");
        g(
            incomplete.parent().unwrap(),
            &[
                "-c",
                "core.longpaths=false",
                "clone",
                "-qb",
                "dev",
                fx.origin.to_str().unwrap(),
                fresh.to_str().unwrap(),
            ],
        );
        g(&fresh, &["-c", "core.longpaths=false", "pull", "--ff-only"]);
        assert_eq!(g(&fresh, &["status", "--porcelain"]), "");
        assert!(fresh.join(&new).is_file());
    }
    let _version = fixture_writer_version_guard("1.25.3");
    write(&fx.helper_dir, notes, "ordinary compact edit\n");
    let out = run_project_sync_with_activation(
        &fx.helper_db,
        fx.helper_db
            .get_repository(fx.helper_repo)
            .unwrap()
            .project_id
            .unwrap(),
        Some(w.helper_home.path().to_path_buf()),
        true,
    )
    .unwrap();
    assert_eq!(
        fx.remote_file("helper-dev", notes).as_deref(),
        Some("ordinary compact edit\n"),
        "{out:?}",
    );
    let data = fx.remote_file("helper-dev", &v3_notes).unwrap();
    let ledger = ClockLedger::parse_at(data.as_bytes(), &v3_notes).unwrap();
    assert!(ledger.entries[FILE_KEY].src.starts_with("w2:"));
    assert!(fx.remote_file("helper-dev", &v2_notes).is_none());
    w.check_origin();
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn compact_chronology_unavailable_atomic_keeps_background_v2_import_working() {
    use crate::git_sync::{
        commit_files_onto_rev, fetch_shared_heads, FileChange, FileContent, NetError, NetErrorKind,
    };
    use crate::sync::autocommit::{SDH_COMMIT_EMAIL, SDH_COMMIT_NAME};
    use crate::sync::clock_stamp::committed_edit_delta;
    use crate::sync::edit_clocks::{ledger_path, parse_protocol, value_hash, PROTOCOL_PATH};

    const BUGS: &str = "docs/bug-reports.md";
    let w = World::new();
    let fx = &w.fx;
    let root = &fx.main_dir;
    let git = gb();
    let owner = |version| fixture_maintain_at_version(&fx.main_db, &git, fx.main_repo, version);
    let status = || maintenance_status(&fx.main_db, fx.main_repo);
    let chronology = || {
        parse_protocol(fx.remote_file("dev", PROTOCOL_PATH).unwrap().as_bytes())
            .unwrap()
            .chronology
    };
    let bugs = || fx.main_db.list_bugs_by_repo(fx.main_repo, true).unwrap();

    fx.main_db
        .set_setting("auto_sync_enabled", "false")
        .unwrap();
    fx.main_db
        .set_project_auto_sync(fx.project_id, false)
        .unwrap();
    configure_shared_mode(&fx.main_db, &git, fx.main_repo, true, false).unwrap();
    owner("1.25.2");
    owner("1.25.2");
    assert_eq!(status().state, "verified", "{:?}", status());
    assert_eq!(chronology(), 2);
    assert!(bugs().is_empty());
    let before = g(root, &["rev-parse", "HEAD"]);
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(before.as_str()));

    // Another owner installation has already published a valid v2 bug edit
    // and its 1.25.3 declaration. The local installation has not fetched it.
    let body =
        b"- B-000001 | 2026-12-01 | imported while v3 waits | minor | other | created | 0 | \n";
    let mut journal =
        committed_edit_delta(BUGS, None, Some(body), (b"", b""), 1_767_225_600).unwrap();
    let binding = value_hash(format!("{before}:{BUGS}").as_bytes());
    for entry in journal.entries.values_mut() {
        entry.src = format!("w2:{}", &binding[..16]);
    }
    let change = |path: &str, bytes| FileChange {
        rel_path: path.into(),
        content: Some(FileContent::Bytes(bytes)),
    };
    let published_v2 = commit_files_onto_rev(
        &git,
        root,
        &before,
        &[
            change(BUGS, body.to_vec()),
            change(
                &ledger_path(BUGS),
                journal.serialize().unwrap().into_bytes(),
            ),
            change(
                ".sdh/app-versions/owner.json",
                b"{\"app_version\":\"1.25.3\"}\n".to_vec(),
            ),
        ],
        "chore(sdh-sync): sync shared files\n\nSDH-Participant: Owner",
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
    .unwrap()
    .unwrap();
    g(&fx.origin, &["config", "receive.advertiseAtomic", "false"]);
    g(
        root,
        &[
            "push",
            "-q",
            "origin",
            &format!("{published_v2}:refs/heads/dev"),
        ],
    );
    assert_eq!(g(root, &["rev-parse", "HEAD"]), before);

    let attempt_with_reobservation = |reobserve: &dyn Fn() -> Result<(), NetError>| {
        let _version = fixture_writer_version_guard("1.25.3");
        let fetches = std::cell::Cell::new(0);
        fixture_maintenance_with_fetch(&fx.main_db, &git, fx.main_repo, &|git, root| {
            fetches.set(fetches.get() + 1);
            if fetches.get() == 2 {
                reobserve()?;
            }
            fetch_shared_heads(git, root)
        });
        assert_eq!(fetches.get(), 2);
        let waiting = status();
        assert!(
            waiting
                .detail
                .as_ref()
                .unwrap()
                .contains("does not support --atomic"),
            "{waiting:?}"
        );
        assert_eq!(g(root, &["rev-parse", "HEAD"]), before, "{waiting:?}");
        assert!(bugs().is_empty());
        waiting.detail.unwrap()
    };
    let unknown = attempt_with_reobservation(&|| {
        Err(NetError {
            kind: NetErrorKind::Timeout,
            message: "fixture post-push fetch timeout".into(),
        })
    });
    assert!(
        unknown.contains("cannot re-observe enrolled refs"),
        "{unknown}"
    );

    let moved_v2 = commit_files_onto_rev(
        &git,
        root,
        &published_v2,
        &[change(
            "ordinary.txt",
            b"advance the owner ref during re-observation\n".to_vec(),
        )],
        "ordinary edit",
        "Owner",
        "owner@example.com",
    )
    .unwrap()
    .unwrap();
    let moved = attempt_with_reobservation(&|| {
        g(
            root,
            &[
                "push",
                "-q",
                "origin",
                &format!("{moved_v2}:refs/heads/dev"),
            ],
        );
        Ok(())
    });
    assert!(moved.contains("enrolled refs changed"), "{moved}");
    let v2_refs = w.origin_refs();
    assert!(
        owner("1.25.3"),
        "a committed v2 import invalidates the UI even while v3 retries"
    );
    let waiting = status();
    assert!(
        waiting
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("does not support --atomic")),
        "{waiting:?}",
    );
    assert_eq!(waiting.state, "retrying", "{waiting:?}");
    assert_eq!(w.origin_refs(), v2_refs);
    assert_eq!(chronology(), 2);
    assert_eq!(g(root, &["rev-parse", "HEAD"]), moved_v2, "{waiting:?}");
    assert_eq!(bugs()[0].description, "imported while v3 waits");

    g(&fx.origin, &["config", "receive.advertiseAtomic", "true"]);
    let background_pass = || {
        let _version = fixture_writer_version_guard("1.25.3");
        let ticket = maintenance_candidates(&fx.main_db)
            .into_iter()
            .find(|a| a.id == fx.main_repo)
            .expect("automatic maintenance remains scheduled with autosync off");
        run_chronology_attempt(&fx.main_db, &git, ticket);
    };
    background_pass();
    assert_eq!(chronology(), 3, "{:?}", status());
    background_pass();
    assert_eq!(status().state, "verified", "{:?}", status());
    assert_eq!(
        fx.remote_rev("dev").unwrap(),
        g(root, &["rev-parse", "HEAD"])
    );
    assert_eq!(bugs().len(), 1);
    w.check_origin();
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn compact_chronology_restarts_from_published_files_without_an_origin() {
    use crate::git_sync::{commit_files_onto_rev, FileChange, FileContent};
    use crate::sync::autocommit::{SDH_COMMIT_EMAIL, SDH_COMMIT_NAME};
    use crate::sync::edit_clocks::{
        compact_ledger_path, ledger_path, parse_protocol, value_hash, ClockEntry, ClockLedger,
        FILE_KEY, PROTOCOL_PATH,
    };
    const PATH: &str = "docs/todo-notes.md";
    for manual in [true, false] {
        let w = World::new();
        let fx = &w.fx;
        let root = &fx.main_dir;
        let git = gb();
        configure_shared_mode(&fx.main_db, &git, fx.main_repo, true, true).unwrap();
        let structure = fs::read(root.join(ss::STRUCTURE_REL_PATH)).unwrap();
        g(root, &["add", "-f", ss::STRUCTURE_REL_PATH]);
        g(root, &["commit", "-qm", "trusted owner structure"]);
        write(root, PATH, "snapshot data\n");
        g(root, &["add", "-f", PATH]);
        if manual {
            g(
                root,
                &[
                    "commit",
                    "-qm",
                    "real author delta",
                    "--date=2026-01-01T00:00:00Z",
                ],
            );
        } else {
            g(
                root,
                &[
                    "-c",
                    &format!("user.name={SDH_COMMIT_NAME}"),
                    "-c",
                    &format!("user.email={SDH_COMMIT_EMAIL}"),
                    "commit",
                    "-qm",
                    "chore(sdh-sync): sync shared files",
                    "-m",
                    "SDH-Participant: Owner",
                ],
            );
        }
        let old = g(root, &["rev-parse", "HEAD"]);
        let mut journal = ClockLedger::new(PATH);
        journal.stamp(
            FILE_KEY,
            ClockEntry {
                h: value_hash(b"snapshot data\n"),
                t: 42,
                src: "unproved".into(),
                del: false,
            },
        );
        // T-000355: the journal of a file deleted long before the restart.
        const GONE: &str = "docs/InOutBox/inbox/peer/ANNOUNCE-001_gone.md";
        let mut tombstone = ClockLedger::new(GONE);
        tombstone.stamp(
            FILE_KEY,
            ClockEntry {
                h: String::new(),
                t: 41,
                src: "w:gone".into(),
                del: true,
            },
        );
        let patch = |rel: &str, content: Vec<u8>| FileChange {
            rel_path: rel.into(),
            content: Some(FileContent::Bytes(content)),
        };
        let version = "{\"app_version\":\"1.26.9\"}\n";
        let orphan = commit_files_onto_rev(
            &git, root, &old, &[
                patch(PROTOCOL_PATH, serde_json::to_vec(&serde_json::json!({
                    "chronology": 2, "activated_at": "2026-12-01T00:00:00Z", "baseline_commit": old,
                })).unwrap()),
                patch(&ledger_path(PATH), journal.serialize().unwrap().into_bytes()),
                patch(&ledger_path(GONE), tombstone.serialize().unwrap().into_bytes()),
                patch(".sdh/app-versions/owner.json", version.as_bytes().to_vec()),
                patch(ss::STRUCTURE_REL_PATH, structure),
            ], "unproved old marker", "Fixture", "fixture@example.invalid",
        ).unwrap().unwrap();
        g(
            root,
            &["push", "-q", "origin", &format!("{orphan}:refs/heads/dev")],
        );
        let attempt = || fixture_maintain_at_version(&fx.main_db, &git, fx.main_repo, "1.26.9");
        let status = || maintenance_status(&fx.main_db, fx.main_repo);
        attempt();
        let protocol =
            parse_protocol(fx.remote_file("dev", PROTOCOL_PATH).unwrap().as_bytes()).unwrap();
        assert_eq!(protocol.chronology, 3, "{:?}", status());
        assert_eq!(protocol.baseline_commit, orphan);
        assert_eq!(fx.remote_file("dev", &ledger_path(GONE)), None);
        let new = compact_ledger_path(PATH).unwrap();
        let text = fx.remote_file("dev", &new).unwrap();
        let entry = ClockLedger::parse_at(text.as_bytes(), &new)
            .unwrap()
            .entries
            .remove(FILE_KEY)
            .unwrap();
        if manual {
            assert_eq!(entry.t, 1_767_225_600);
            assert!(entry.src.starts_with("m:"));
        } else {
            // T-000348: nothing proves the time, so the file precedes any edit.
            assert_eq!((entry.t, entry.src.as_str()), (i64::MIN, "initial"));
        }
        assert_eq!(
            fx.remote_file("dev", PATH).as_deref(),
            Some("snapshot data\n")
        );
        let published = fx.remote_rev("dev").unwrap();
        attempt();
        assert_eq!(status().state, "verified", "{:?}", status());
        assert_eq!(fx.remote_rev("dev").unwrap(), published);

        // T-000349: a no-ff release that dev is fast-forwarded to leaves the
        // transition behind a second parent.
        let tree = |rev: &str| g(root, &["rev-parse", &format!("{rev}^{{tree}}")]);
        let after = tree(&published);
        let merge = |first: &str, second: &str, subject: &str| {
            let args = [
                "commit-tree",
                &after,
                "-p",
                first,
                "-p",
                second,
                "-m",
                subject,
            ];
            let tip = g(root, &args);
            g(root, &["push", "-q", "origin", &format!("{tip}:dev")]);
            for _ in 0..2 {
                attempt();
            }
            assert_eq!(status().state, "verified", "{subject}: {:?}", status());
            assert_eq!(fx.remote_rev("dev").unwrap(), tip, "{subject}");
            tip
        };
        let released = merge(&orphan, &published, "release");
        // The other way round: the copy delivered to a participant is on the
        // first-parent lineage, the owner's own transition is not.
        let work = g(
            root,
            &[
                "commit-tree",
                &tree(&orphan),
                "-p",
                &orphan,
                "-m",
                "participant work",
            ],
        );
        let copy = g(
            root,
            &[
                "-c",
                &format!("user.name={SDH_COMMIT_NAME}"),
                "-c",
                &format!("user.email={SDH_COMMIT_EMAIL}"),
                "commit-tree",
                &after,
                "-p",
                &work,
                "-m",
                &g(root, &["log", "-1", "--format=%B", &published]),
            ],
        );
        merge(&copy, &released, "merge of the published dev");
        w.check_origin();
    }
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn an_unchanged_repository_is_not_checked_again_after_a_refusal() {
    let w = World::new();
    let fx = &w.fx;
    let root = &fx.main_dir;
    let git = gb();
    configure_shared_mode(&fx.main_db, &git, fx.main_repo, true, true).unwrap();
    write(root, "docs/todo.md", &task_line("T-000001", "seed", "open"));
    g(root, &["add", "-f", "docs/todo.md"]);
    // A service commit of a login that is not enrolled can never be replayed.
    g(
        root,
        &[
            "-c",
            "user.name=Solo Dev Hub",
            "-c",
            "user.email=noreply@solodevhub.app",
            "commit",
            "-qm",
            "chore(sdh-sync): sync shared files",
            "-m",
            "SDH-Participant: stranger",
        ],
    );
    g(root, &["push", "-q", "origin", "dev"]);
    let status = || maintenance_status(&fx.main_db, fx.main_repo);
    let proofs = || fixture_maintenance_trace(&fx.main_db, &git, fx.main_repo).1;
    for _ in 0..3 {
        proofs();
    }
    let refused = status();
    assert_eq!(refused.state, "blocked", "{refused:?}");
    assert_eq!(proofs(), 0, "the same inputs give the same refusal");
    assert_eq!(status().detail, refused.detail, "the reason stays visible");
    let tip = fx.remote_rev("dev").unwrap();
    let tree = g(root, &["rev-parse", &format!("{tip}^{{tree}}")]);
    let next = g(root, &["commit-tree", &tree, "-p", &tip, "-m", "ordinary"]);
    g(root, &["push", "-q", "origin", &format!("{next}:dev")]);
    assert_eq!(proofs(), 1, "a changed ref is checked again");
}

/// A shared repository whose chronology has been verified.
fn verified_world() -> World {
    let w = World::new();
    let fx = &w.fx;
    configure_shared_mode(&fx.main_db, &gb(), fx.main_repo, true, true).unwrap();
    let mut status = maintenance_status(&fx.main_db, fx.main_repo);
    for _ in 0..4 {
        status = fixture_maintenance_paused(&fx.main_db, &gb(), fx.main_repo, &|| {});
    }
    assert_eq!(status.state, "verified", "{status:?}");
    w
}

/// An ordinary commit published from elsewhere: the checkout falls behind.
fn publish_commit(w: &World, rel: &str, text: &str, message: &[&str]) -> String {
    let fx = &w.fx;
    let other = tempfile::tempdir().unwrap();
    let dir = other.path().join("clone");
    let origin = fx.origin.to_string_lossy();
    g(
        other.path(),
        &["clone", "-q", "-b", "dev", &origin, &dir.to_string_lossy()],
    );
    crate::sync::shared::test_support::configure(&dir);
    write(&dir, rel, text);
    g(&dir, &["add", "-f", rel]);
    g(&dir, message);
    g(&dir, &["push", "-q", "origin", "dev"]);
    g(&dir, &["rev-parse", "HEAD"])
}

/// Both installs verified, the helper on `helper-dev`.
fn verified_pair() -> World {
    let w = verified_world();
    let fx = &w.fx;
    write(
        &fx.main_dir,
        ".sdh/requests/helper.json",
        r#"{"login":"helper","branch":"helper-dev"}"#,
    );
    approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
    let attempt = |db: &AppDb, id| fixture_maintenance_paused(db, &gb(), id, &|| {});
    g(&fx.helper_dir, &["fetch", "-q", "origin"]);
    g(&fx.helper_dir, &["merge", "-q", "--ff-only", "origin/dev"]);
    g(&fx.helper_dir, &["push", "-q", "origin", "helper-dev"]);
    let mut states = (String::new(), String::new());
    for _ in 0..5 {
        let helper = attempt(&fx.helper_db, fx.helper_repo);
        let owner = attempt(&fx.main_db, fx.main_repo);
        states = (format!("{helper:?}"), format!("{owner:?}"));
        if helper.state == "verified" && owner.state == "verified" {
            return w;
        }
    }
    panic!("helper {} owner {}", states.0, states.1);
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn a_participants_lost_branch_does_not_stop_the_others() {
    let _version = fixture_writer_version_guard("1.26.11");
    let w = verified_pair();
    let fx = &w.fx;
    let root = &fx.main_dir;
    let missing = || {
        let rows = participants_activity(&fx.main_db, &gb(), fx.main_repo).unwrap();
        rows.iter()
            .any(|row| row.login == "helper" && row.branch_missing)
    };
    assert!(!missing());
    g(&fx.origin, &["update-ref", "-d", "refs/heads/helper-dev"]);
    g(root, &["reset", "-q", "--hard", "origin/dev"]);
    write(
        root,
        "docs/todo.md",
        &task_line("T-000001", "go on", "open"),
    );
    g(root, &["add", "-f", "docs/todo.md"]);
    g(root, &["commit", "-qm", "task"]);
    g(root, &["push", "-q", "origin", "dev"]);
    let status = settle_history(&w);
    assert_eq!(status.state, "verified", "{status:?}");
    assert!(missing());
    w.sync_owner();
    assert!(fx.remote_rev("helper-dev").is_none(), "not ours to restore");

    // GitHub did not answer: nobody can tell a lost branch from a lost link.
    let origin = fx.origin.to_string_lossy().into_owned();
    g(root, &["remote", "set-url", "origin", "./unavailable"]);
    let status = fixture_maintenance_paused(&fx.main_db, &gb(), fx.main_repo, &|| {});
    assert_eq!(
        (status.state, status.phase),
        ("retrying", "fetch"),
        "{status:?}"
    );
    assert!(!missing());
    g(root, &["remote", "set-url", "origin", &origin]);
    assert_eq!(settle_history(&w).state, "verified");
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn the_owner_moves_a_participant_removes_them_and_takes_them_back() {
    let _version = fixture_writer_version_guard("1.26.11");
    let w = verified_pair();
    let fx = &w.fx;
    let helper = &fx.helper_dir;
    // The helper has published a task of their own.
    g(helper, &["reset", "-q", "--hard", "origin/helper-dev"]);
    write(
        helper,
        "docs/todo.md",
        &task_line("T-500000", "by the helper", "open"),
    );
    g(helper, &["add", "-f", "docs/todo.md"]);
    g(helper, &["commit", "-qm", "task"]);
    g(
        helper,
        &["push", "-q", "origin", "HEAD:helper-dev", "HEAD:helper/two"],
    );
    g(
        helper,
        &["push", "-q", "origin", "origin/master:refs/heads/old"],
    );

    let options = || member_options(&fx.main_db, &gb(), fx.main_repo, "helper").unwrap();
    let change = |branch| change_member(&fx.main_db, &gb(), fx.main_repo, "helper", branch);
    let found = options();
    let ready: Vec<_> = found
        .branches
        .iter()
        .map(|b| (b.name.as_str(), b.ready))
        .collect();
    assert_eq!(ready, [("helper/two", true), ("old", false)]);
    assert_eq!((found.unmerged, found.outdated.len()), (1, 0));
    for refused in ["old", "dev", "nowhere"] {
        assert!(change(Some(refused)).is_err(), "{refused}");
    }
    let structure = || {
        let text = fx.remote_file("dev", ss::STRUCTURE_REL_PATH).unwrap();
        ss::parse_structure(text.as_bytes()).unwrap()
    };
    change(Some("helper/two")).unwrap();
    assert_eq!(structure().participants[0].branch, "helper/two");
    assert_eq!(structure().participants[0].band_start, 500_000);
    let helper_attempt =
        || fixture_maintenance_paused(&fx.helper_db, &gb(), fx.helper_repo, &|| {});
    helper_attempt();
    assert_eq!(
        fx.helper_db
            .get_autocommit_branch(fx.helper_repo)
            .unwrap()
            .as_deref(),
        Some("helper/two"),
        "the setting follows the owner's choice"
    );
    assert_eq!(settle_history(&w).state, "verified");

    change(None).unwrap();
    let left = structure();
    assert!(left.participants.is_empty() && ss::is_former(&left, "helper"));
    assert_eq!(ss::band_for(&left, "owner"), Some((1, 499_999)));
    let status = settle_history(&w);
    assert_eq!(
        status.state, "verified",
        "their edits still count: {status:?}"
    );
    helper_attempt();
    assert_eq!(fx.helper_status().as_deref(), Some("removed"));
    let before = fx.remote_rev("helper/two");
    w.sync_helper();
    assert_eq!(
        fx.remote_rev("helper/two"),
        before,
        "nothing is written any more"
    );
    let asked = || fx.remote_file("dev", ".sdh/requests/helper.json").is_some();
    assert!(!asked(), "a sync is not a request to return");
    assert_eq!(fx.helper_status().as_deref(), Some("removed"));
    ask_to_return(&fx.helper_db, fx.helper_repo).unwrap();
    helper_attempt();
    assert!(asked());
    assert_eq!(fx.helper_status().as_deref(), Some("pending_approval"));

    g(&fx.main_dir, &["fetch", "-q", "origin"]);
    g(&fx.main_dir, &["reset", "-q", "--hard", "origin/dev"]);
    approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
    assert_eq!(structure().participants[0].band_start, 500_000);
    helper_attempt();
    assert_eq!(fx.helper_status(), None);
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn a_record_dropped_by_a_merge_comes_back_from_the_branch_that_has_it() {
    const REL: &str = "docs/todo.md";
    let w = verified_pair();
    let fx = &w.fx;
    let commit = |dir: &Path, rows: &[&str]| {
        let text: String = rows
            .iter()
            .map(|id| match *id {
                "" => "\n## v9.0.0 - later\n\n".to_string(),
                id => task_line(id, "work", "open"),
            })
            .collect();
        write(dir, REL, &text);
        g(dir, &["add", "-f", REL]);
        g(dir, &["commit", "-qm", "tasks"]);
    };
    for (dir, branch) in [(&fx.main_dir, "dev"), (&fx.helper_dir, "helper-dev")] {
        g(dir, &["fetch", "-q", "origin"]);
        g(dir, &["reset", "-q", "--hard", &format!("origin/{branch}")]);
    }
    commit(&fx.helper_dir, &["T-500000", "", "T-500001"]);
    g(&fx.helper_dir, &["push", "-q", "origin", "helper-dev"]);
    let root = &fx.main_dir;
    commit(root, &["T-000001"]);
    g(root, &["fetch", "-q", "origin"]);
    let merge = [
        "merge",
        "-q",
        "--no-commit",
        "-s",
        "ours",
        "origin/helper-dev",
    ];
    g(root, &merge);
    commit(root, &["T-000001", "T-500000"]);
    g(root, &["push", "-q", "origin", "dev"]);
    let status = settle_history(&w);
    assert_eq!(status.state, "verified", "{status:?}");
    for branch in ["dev", "helper-dev"] {
        let text = fx.remote_file(branch, REL).unwrap();
        for id in ["T-000001", "T-500000", "T-500001"] {
            assert_eq!(text.matches(id).count(), 1, "{branch}: {id} in {text}");
        }
        let heading = text.find("## v9.0.0 - later").expect("the heading too");
        assert!(heading < text.find("T-500001").unwrap(), "{text}");
    }
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn a_row_one_merge_wrote_and_another_dropped_stays_gone() {
    const REL: &str = "docs/todo.md";
    let w = verified_pair();
    let fx = &w.fx;
    let commit = |dir: &Path, ids: &[&str]| {
        let rows: String = ids.iter().map(|id| task_line(id, "work", "open")).collect();
        write(dir, REL, &rows);
        g(dir, &["add", "-f", REL]);
        g(dir, &["commit", "-qm", "tasks"]);
    };
    for (dir, branch) in [(&fx.main_dir, "dev"), (&fx.helper_dir, "helper-dev")] {
        g(dir, &["fetch", "-q", "origin"]);
        g(dir, &["reset", "-q", "--hard", &format!("origin/{branch}")]);
    }
    let root = &fx.main_dir;
    commit(root, &["T-000001"]);
    let merges: [(&[&str], &[&str]); 2] = [
        (&["T-500001"], &["T-000001", "T-500001", "T-700000"]),
        (
            &["T-500001", "T-500002"],
            &["T-000001", "T-500001", "T-500002"],
        ),
    ];
    for (theirs, merged) in merges {
        commit(&fx.helper_dir, theirs);
        g(&fx.helper_dir, &["push", "-q", "origin", "helper-dev"]);
        g(root, &["fetch", "-q", "origin"]);
        let merge = [
            "merge",
            "-q",
            "--no-commit",
            "-s",
            "ours",
            "origin/helper-dev",
        ];
        g(root, &merge);
        commit(root, merged);
    }
    g(root, &["push", "-q", "origin", "dev"]);
    let status = settle_history(&w);
    assert_eq!(status.state, "verified", "{status:?}");
    for branch in ["dev", "helper-dev"] {
        let text = fx.remote_file(branch, REL).unwrap();
        for id in ["T-000001", "T-500001", "T-500002"] {
            assert_eq!(text.matches(id).count(), 1, "{branch}: {id} in {text}");
        }
        assert!(!text.contains("T-700000"), "{branch}: {text}");
    }
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn a_letter_that_waits_for_the_checkout_says_why() {
    let w = verified_world();
    let fx = &w.fx;
    let root = &fx.main_dir;
    g(root, &["reset", "-q", "--hard"]);
    let plain = TempDir::new().unwrap();
    let reader = plain.path().join("reader");
    fs::create_dir(&reader).unwrap();
    let project = fx
        .main_db
        .create_project("Reader", None, "standard")
        .unwrap();
    let reader_id = fx
        .main_db
        .insert_local_repository(
            reader.to_str().unwrap(),
            "reader",
            Some(project.id),
            Some("server"),
        )
        .map(|repo| fx.main_db.bump_repo_id(repo.id))
        .unwrap();
    fx.main_db.add_peer_link(fx.main_repo, reader_id).unwrap();
    write(
        &reader,
        "docs/InOutBox/outbox/api/NOTE-1_hello.md",
        "hello\n",
    );
    let arrived = || {
        root.join("docs/InOutBox/inbox/reader/NOTE-1_hello.md")
            .exists()
    };
    let reasons = |result: &SyncResult| {
        let mine = result
            .holds
            .iter()
            .filter(|hold| hold.repo_id == fx.main_repo);
        mine.map(|hold| (hold.code.clone(), hold.params.clone()))
            .collect::<Vec<_>>()
    };
    let reason = |code: &str, params: &[&str]| {
        let params = params.iter().map(|p| p.to_string()).collect();
        vec![(code.to_string(), params)]
    };
    g(root, &["switch", "-qc", "feature"]);
    let result = w.sync_owner();
    assert!(!arrived());
    assert_eq!(
        reasons(&result),
        reason("branch", &["feature", "dev"]),
        "{result:?}"
    );

    g(root, &["switch", "-q", "dev"]);
    write(root, "code.txt", "mine\n");
    g(root, &["add", "code.txt"]);
    g(root, &["commit", "-qm", "code"]);
    let result = w.sync_owner();
    if !arrived() {
        assert_eq!(
            reasons(&result),
            reason("unpushed", &["1", "dev"]),
            "{result:?}"
        );
        g(root, &["fetch", "-q", "origin"]);
        g(root, &["merge", "-q", "--no-edit", "origin/dev"]);
        g(root, &["push", "-q", "origin", "dev"]);
        let result = w.sync_owner();
        assert!(arrived(), "{result:?}");
    }
    let result = w.sync_owner();
    assert!(reasons(&result).is_empty(), "{result:?}");
}

/// Attempts until the published history needs no more repairs.
fn settle_history(w: &World) -> crate::sync::shared::ChronologyStatus {
    let fx = &w.fx;
    let attempt = || fixture_maintenance_paused(&fx.main_db, &gb(), fx.main_repo, &|| {});
    let mut status = attempt();
    for _ in 0..3 {
        if status.state == "verified" {
            break;
        }
        status = attempt();
    }
    status
}

fn published_clocks(w: &World, rel: &str) -> edit_clocks::ClockLedger {
    let path = edit_clocks::compact_ledger_path(rel).unwrap();
    let text = w.fx.remote_file("dev", &path).expect("published journal");
    edit_clocks::ClockLedger::parse_at(text.as_bytes(), &path).unwrap()
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn rows_written_while_resolving_a_merge_get_the_time_of_the_merge() {
    use crate::sync::edit_clocks::{field_key, row_key};
    const REL: &str = "docs/todo.md";
    let w = verified_world();
    let fx = &w.fx;
    let root = &fx.main_dir;
    g(root, &["reset", "-q", "--hard"]);
    let now = chrono::Utc::now().timestamp();
    let rows = |rows: &[(&str, &str)]| {
        let rows = rows.iter().map(|(id, title)| task_line(id, title, "open"));
        rows.collect::<Vec<_>>().concat()
    };
    let commit = |args: &[&str], text: &str, before: i64| {
        write(root, REL, text);
        g(root, &["add", "-f", REL]);
        let date = format!("--date=@{} +0000", now - before);
        g(root, &[args, &[date.as_str()]].concat());
    };
    let new = ["commit", "-qm", "task"];
    commit(
        &new,
        &rows(&[("T-000001", "seed"), ("T-000009", "gone")]),
        50,
    );
    g(root, &["switch", "-qc", "side"]);
    let side = [
        ("T-000001", "seed"),
        ("T-000009", "gone"),
        ("T-000002", "side"),
    ];
    commit(&new, &rows(&side), 40);
    g(root, &["switch", "-q", "dev"]);
    let ours = [
        ("T-000001", "ours"),
        ("T-000009", "gone"),
        ("T-000002", "other"),
    ];
    commit(&new, &rows(&ours), 30);
    // Both sides took one number. The person leaves it to the older row and
    // gives the newer one another: that choice stands.
    let merge = [
        "merge",
        "-q",
        "--no-commit",
        "--no-ff",
        "-s",
        "ours",
        "side",
    ];
    g(root, &merge);
    let merged = [
        ("T-000001", "ours"),
        ("T-000002", "side"),
        ("T-000003", "other"),
    ];
    commit(&["commit", "-qm", "merge side"], &rows(&merged), 20);
    let text = std::fs::read_to_string(root.join(REL)).unwrap();
    g(root, &["push", "-q", "origin", "dev"]);

    let status = settle_history(&w);
    assert_eq!(status.state, "verified", "{status:?}");
    assert_eq!(fx.remote_file("dev", REL).as_deref(), Some(text.as_str()));
    let clocks = published_clocks(&w, REL);
    let time = |key: &str| clocks.get(key).map(|e| (e.t - now, e.del));
    assert_eq!(time(&row_key("T-000003")), Some((-20, false)));
    assert_eq!(time(&field_key("T-000003", 1)), Some((-20, false)));
    assert_eq!(time(&row_key("T-000009")), Some((-20, true)));
    let kept = clocks.get(&field_key("T-000002", 1)).unwrap();
    assert_eq!(kept.src, "initial", "the choice outlives the newer edit");
    // Taking a row over from one side is no new edit.
    assert_eq!(time(&field_key("T-000001", 1)), Some((-30, false)));
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn repeated_numbers_and_rows_without_evidence_do_not_stop_the_repository() {
    const REL: &str = "docs/done.md";
    let w = verified_world();
    let fx = &w.fx;
    let root = &fx.main_dir;
    g(root, &["reset", "-q", "--hard"]);
    let publish = |text: &str, message: &[&str]| {
        write(root, REL, text);
        g(root, &["add", "-f", REL]);
        g(root, message);
        g(root, &["push", "-q", "origin", "dev"]);
    };
    let row = |text: &str| format!("- O-000150 | {text} |\n");
    let head = "## 2026-12-30\n\n";
    let (a, b, c) = (row("closed"), row("a correction"), row("one more"));
    publish(&format!("{head}{a}{b}{c}"), &["commit", "-qm", "done"]);
    publish(&format!("{head}{a}{c}{b}"), &["commit", "-qm", "reorder"]);
    // Nothing vouches for what a service commit brought without a stamp, and
    // the file has to be put together again around it.
    let stray = "- O-000151 | nobody stamped this |\n";
    let text = format!("{head}{a}{c}{b}{stray}");
    let unstamped: Vec<_> = UNPROVABLE
        .iter()
        .map(|arg| arg.replace("stranger", "owner"))
        .collect();
    publish(
        &text,
        &unstamped.iter().map(String::as_str).collect::<Vec<_>>(),
    );

    let status = settle_history(&w);
    assert_eq!(status.state, "verified", "{status:?}");
    assert_eq!(fx.remote_file("dev", REL).as_deref(), Some(text.as_str()));
    let clocks = published_clocks(&w, REL);
    let stray = clocks.get(&edit_clocks::row_key("O-000151")).unwrap();
    assert_eq!(stray.src, "initial");
    // An ordinary edit decides about such a row from now on.
    g(root, &["fetch", "-q", "origin"]);
    g(root, &["reset", "-q", "--hard", "origin/dev"]);
    let edited = text.replace("nobody stamped this", "edited");
    publish(&edited, &["commit", "-qm", "edit"]);
    let status = settle_history(&w);
    assert_eq!(status.state, "verified", "{status:?}");
    assert_eq!(fx.remote_file("dev", REL).as_deref(), Some(edited.as_str()));
}

/// A service commit of a login that is not enrolled can never be proved.
const UNPROVABLE: [&str; 9] = [
    "-c",
    "user.name=Solo Dev Hub",
    "-c",
    "user.email=noreply@solodevhub.app",
    "commit",
    "-qm",
    "chore(sdh-sync): sync shared files",
    "-m",
    "SDH-Participant: stranger",
];

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn a_long_history_is_read_at_once_and_leaves_the_repository_free() {
    let w = verified_world();
    let fx = &w.fx;
    let git = gb();
    for n in 1..=3 {
        let id = format!("T-{n:06}");
        let text = task_line(&id, "published", "open");
        publish_commit(&w, "docs/todo.md", &text, &["commit", "-qm", "task"]);
    }
    crate::sync::shared::edit_history::fixture_forget_replays(&fx.main_dir);
    let batch = crate::sync::shared::edit_history::TEST_BATCH.replace(1);
    let free = std::cell::Cell::new(0);
    let status = fixture_maintenance_paused(&fx.main_db, &git, fx.main_repo, &|| {
        let guard = specs_policy_guard(fx.main_repo);
        assert!(guard.try_lock().is_ok(), "others can use the repository");
        free.set(free.get() + 1);
    });
    // The repair of the published history takes a second attempt to settle.
    assert!(free.get() > 3, "read in portions: {}", free.get());
    assert!(
        !status
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("pending; checked"),
        "one attempt reads all of it: {status:?}"
    );
    let status = fixture_maintenance_paused(&fx.main_db, &git, fx.main_repo, &|| {});
    assert_eq!(status.state, "verified", "{status:?}");

    // The published branch moves while the history is being read.
    let text = task_line("T-000009", "first", "open");
    publish_commit(&w, "docs/todo.md", &text, &["commit", "-qm", "task"]);
    let moved = std::cell::Cell::new(None);
    let status = fixture_maintenance_paused(&fx.main_db, &git, fx.main_repo, &|| {
        if moved.take().is_none() {
            let text = task_line("T-000009", "second", "open");
            publish_commit(&w, "docs/todo.md", &text, &["commit", "-qm", "task"]);
            g(&fx.main_dir, &["fetch", "-q", "origin"]);
        }
        moved.set(fx.remote_rev("dev"));
    });
    crate::sync::shared::edit_history::TEST_BATCH.set(batch);
    assert_eq!(
        (status.state, status.phase),
        ("retrying", "fetch"),
        "{status:?}"
    );
    assert_eq!(fx.remote_rev("dev"), moved.take(), "nothing was published");
    for _ in 0..2 {
        fixture_maintenance_paused(&fx.main_db, &git, fx.main_repo, &|| {});
    }
    let status = maintenance_status(&fx.main_db, fx.main_repo);
    assert_eq!(status.state, "verified", "{status:?}");
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn a_checkout_that_is_only_behind_follows_without_a_proof() {
    use crate::sync::shared::edit_history::TEST_CHECKS;
    let w = verified_world();
    let fx = &w.fx;
    let root = &fx.main_dir;
    let attempt = || fixture_maintenance_paused(&fx.main_db, &gb(), fx.main_repo, &|| {});
    let head = || g(root, &["rev-parse", "HEAD"]);
    g(root, &["reset", "-q", "--hard"]);
    let text = task_line("T-000001", "seed", "open");
    let published = publish_commit(&w, "docs/todo.md", &text, &UNPROVABLE);
    let imported = || ss::read_shared_import(&fx.main_db, fx.main_repo).blobs;
    let before = imported();
    let refused = attempt();
    assert_eq!(refused.state, "blocked", "{refused:?}");
    assert_eq!(head(), published, "the checkout is not held back");
    assert_eq!(imported(), before, "the database waits for the proof");

    let checks = TEST_CHECKS.get();
    assert_eq!(attempt().detail, refused.detail);
    assert_eq!(
        TEST_CHECKS.get(),
        checks,
        "the same commits, the same answer"
    );

    // Local work of any kind keeps the checkout where it is.
    let next = publish_commit(&w, "code.txt", "new\n", &["commit", "-qm", "code"]);
    let tracked = g(root, &["ls-files", "--", ".gitattributes"]);
    let kept = std::fs::read(root.join(&tracked)).unwrap();
    write(root, &tracked, "* text=auto\n");
    attempt();
    assert_eq!(head(), published, "an edited checkout stays");
    std::fs::write(root.join(&tracked), kept).unwrap();
    write(root, "mine.txt", "mine\n");
    g(root, &["add", "mine.txt"]);
    g(root, &["commit", "-qm", "mine"]);
    let mine = head();
    attempt();
    assert_eq!(head(), mine, "own commits stay");
    g(root, &["reset", "-q", "--hard", &published]);
    attempt();
    assert_eq!(head(), next);
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn patched_chronology_maintenance_holds_stale_positional_docs_until_the_writer_arrives() {
    const REL: &str = "docs/todo.md";
    const BUGS: &str = "docs/bug-reports.md";
    let bug_id = format!("B-{:06}", ss::FIRST_PARTICIPANT_BAND);
    const PROTOCOL: &str = ".sdh/protocol.json";
    let w = World::new();
    let fx = &w.fx;
    let git = gb();
    configure_shared_mode(&fx.main_db, &git, fx.main_repo, true, true).unwrap();
    write(
        &fx.main_dir,
        ".sdh/requests/helper.json",
        r#"{"login":"helper","branch":"helper-dev"}"#,
    );
    approve_join_request(&fx.main_db, Some(&git), fx.main_repo, "helper").unwrap();
    let a = &fx.main_dir;
    let b = &fx.helper_dir;
    let original = format!(
        "Ordinary paragraph to remove.\n\nKeep this note.\n\n{}",
        task_line("T-000001", "seed", "open")
    );
    let base_time = chrono::Utc::now().timestamp() - 60;
    let commit = |dir: &Path, rel: &str, text: &str, subject: &str, offset: i64| {
        write(dir, rel, text);
        g(dir, &["add", "-f", rel]);
        let date = format!("--date=@{} +0000", base_time + offset);
        g(dir, &["commit", "-qm", subject, &date, "--", rel]);
    };
    commit(
        a,
        REL,
        &original,
        "initialize independent prose and row",
        10,
    );
    commit(
        a,
        BUGS,
        &format!("- {bug_id} | 2026-12-01 | pinned bug | minor | other | created | 0 | \n"),
        "add a bug in the committed snapshot",
        20,
    );
    g(a, &["push", "-q", "origin", "dev"]);
    g(b, &["fetch", "-q", "origin"]);
    g(b, &["merge", "-q", "--ff-only", "origin/dev"]);
    commit(
        a,
        REL,
        &original.replace("Ordinary paragraph to remove.\n\n", ""),
        "delete only the paragraph",
        30,
    );
    g(a, &["push", "-q", "origin", "dev"]);
    commit(
        b,
        REL,
        &original.replace("| open |", "| review |"),
        "edit only the task",
        40,
    );
    g(b, &["push", "-q", "origin", "helper-dev"]);
    // This scenario exercises the 1.25.2 writer prerequisite and v2
    // historical recovery. Compact migration has its own lifecycle tests.
    let owner = || fixture_maintain_at_version(&fx.main_db, &git, fx.main_repo, "1.25.2");
    let helper = || fixture_maintain_at_version(&fx.helper_db, &git, fx.helper_repo, "1.25.2");
    let status = |db, id| maintenance_status(db, id);
    let helper_tip = fx.remote_rev("helper-dev").unwrap();
    owner();
    assert_eq!(status(&fx.main_db, fx.main_repo).phase, "writers");
    assert!(fx.remote_file("dev", PROTOCOL).is_none());
    let held_dev = fx.remote_rev("dev").unwrap();
    let held = run_phase_a_with_chronology(&fx.main_db, &git, fx.project_id)
        .finish(&fx.main_db, Some(&git));
    assert!(
        held.issues
            .iter()
            .any(|i| i.target.as_deref() == Some(PROTOCOL)),
        "{:?}",
        held.issues
    );
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(held_dev.as_str()));
    assert_eq!(
        fx.remote_rev("helper-dev").as_deref(),
        Some(helper_tip.as_str())
    );
    assert!(fx
        .main_db
        .list_bugs_by_repo(fx.main_repo, true)
        .unwrap()
        .is_empty());

    helper(); // discover the trusted structure
    helper(); // the known-shared lane can now publish its writer version
    assert_eq!(status(&fx.helper_db, fx.helper_repo).state, "retrying");
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(held_dev.as_str()));
    assert!(fx
        .remote_file("helper-dev", ".sdh/app-versions/helper.json")
        .is_some());
    // Compatibility is now sufficient, but a checkout-only bad marker is
    // not evidence. Hold it byte-for-byte and do not import the pending bug.
    write(a, PROTOCOL, "not an activation candidate\n");
    owner();
    let blocked = status(&fx.main_db, fx.main_repo);
    assert_eq!(blocked.state, "blocked", "{blocked:?}");
    assert!(blocked.detail.unwrap().contains(PROTOCOL));
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(held_dev.as_str()));
    assert!(fx
        .main_db
        .list_bugs_by_repo(fx.main_repo, true)
        .unwrap()
        .is_empty());
    assert_eq!(
        fs::read_to_string(a.join(PROTOCOL)).unwrap(),
        "not an activation candidate\n"
    );
    fs::remove_file(a.join(PROTOCOL)).unwrap();
    owner();
    assert!(
        fx.remote_file("dev", PROTOCOL).is_some(),
        "{:?}",
        status(&fx.main_db, fx.main_repo)
    );
    g(a, &["merge", "-q", "--ff-only", "origin/dev"]); // isolated checkout now carries the verified commit
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    let snapshot = chronology_for_mirror(&fx.main_db, &repo, &[REL, "docs/done.md", BUGS])
        .unwrap()
        .unwrap();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-12-01T00:00:00Z")
        .unwrap();
    // Change the exact files the old readers would reopen after a boolean
    // gate: the docs, the task ledger, and the number-band attribution.
    let dirty_bug =
        format!("- {bug_id} | 2026-12-01 | dirty local text | minor | other | testing | 9 | \n");
    let dirty_todo = task_line("T-000099", "pending local only", "open");
    write(a, BUGS, &dirty_bug);
    write(a, REL, &dirty_todo);
    let clocks = crate::sync::edit_clocks::ledger_path(REL);
    let old_clocks = fs::read(a.join(&clocks)).ok();
    write(a, &clocks, "not a ledger");
    let old_structure = fs::read_to_string(a.join(ss::STRUCTURE_REL_PATH)).unwrap();
    write(
        a,
        ss::STRUCTURE_REL_PATH,
        &old_structure.replace("\"helper\"", "\"impostor\""),
    );
    super::reconcile_bugs_for_snapshot(&fx.main_db, &repo, Some(&snapshot)).unwrap();
    super::sync_tasks_for_snapshot(&fx.main_db, &repo, Some(&snapshot)).unwrap();
    let bugs = fx.main_db.list_bugs_by_repo(fx.main_repo, true).unwrap();
    assert_eq!(
        (bugs[0].description.as_str(), bugs[0].status.as_str()),
        ("pinned bug", "created")
    );
    assert_eq!(
        fx.main_db
            .list_tasks_by_repo(fx.main_repo, "todo")
            .unwrap()
            .len(),
        1
    );
    let events = fx
        .main_db
        .read_timeline_filtered(
            &TimelineFilter {
                start_date: "1970-01-01".into(),
                end_date: "2100-01-01".into(),
                event_kinds: None,
                project_ids: None,
                repo_ids: Some(vec![fx.main_repo]),
                search: None,
                author: None,
                author_is_me: false,
            },
            0,
            100,
        )
        .unwrap();
    assert!(events
        .iter()
        .any(|e| e.bug_display_id.as_deref() == Some(&bug_id)
            && e.author.as_deref() == Some("helper")
            && e.event_type == "created"));
    assert_eq!(fs::read_to_string(a.join(BUGS)).unwrap(), dirty_bug);
    assert_eq!(fs::read_to_string(a.join(REL)).unwrap(), dirty_todo);
    match old_clocks {
        Some(bytes) => fs::write(a.join(&clocks), bytes).unwrap(),
        None => fs::remove_file(a.join(&clocks)).unwrap(),
    }
    write(a, ss::STRUCTURE_REL_PATH, &old_structure);
    let refs = w.origin_refs();
    for _ in 0..2 {
        owner();
        helper();
        for branch in ["dev", "helper-dev"] {
            let text = fx.remote_file(branch, REL).unwrap();
            assert!(
                !text.contains("Ordinary paragraph to remove."),
                "{branch}: {text}"
            );
            assert!(
                text.contains("Keep this note.") && text.contains("| review |"),
                "{branch}: {text}"
            );
        }
        assert_eq!(
            refs,
            w.origin_refs(),
            "no repeated repair or positional transport"
        );
    }
    assert_eq!(
        status(&fx.main_db, fx.main_repo).state,
        "verified",
        "{:?}",
        status(&fx.main_db, fx.main_repo)
    );
    assert_eq!(
        status(&fx.helper_db, fx.helper_repo).state,
        "verified",
        "{:?}",
        status(&fx.helper_db, fx.helper_repo)
    );
    assert_eq!(
        fx.main_db.list_bugs_by_repo(fx.main_repo, true).unwrap()[0].description,
        "pinned bug"
    );
    assert!(fs::read_to_string(a.join(BUGS))
        .unwrap()
        .contains("dirty local text"));
    w.check_origin();
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn automatic_activation_retries_verified_residue_without_publishing_it() {
    use crate::git_sync::{commit_files_onto_rev, FileChange, FileContent};
    use crate::sync::autocommit::{SDH_COMMIT_EMAIL, SDH_COMMIT_NAME};
    use crate::sync::edit_clocks::{encoded_ledger_path, render_protocol, PROTOCOL_PATH};

    let mut w = World::new();
    w.auto_activate = false;
    w.owner_shares();
    let dir = &w.fx.main_dir;
    let todo_path = "docs/todo.md";
    let accepted = "# Todo\n\n## v1.24.0\n\nStale note\n";
    // These edits happen after the initial sync, not before the test's
    // real-time SDH writers stamped the stock task skeleton.
    let start = chrono::Utc::now().timestamp();
    let git_date = |offset| format!("--date=@{} +0000", start + offset);
    write(dir, todo_path, accepted);
    g(dir, &["add", "-f", todo_path]);
    g(dir, &["commit", "-qm", "accepted text", &git_date(10)]);
    write(dir, todo_path, "# Todo\n");
    g(
        dir,
        &["commit", "-qam", "remove obsolete notes", &git_date(20)],
    );
    write(dir, todo_path, accepted);
    g(
        dir,
        &[
            "-c",
            &format!("user.name={SDH_COMMIT_NAME}"),
            "-c",
            &format!("user.email={SDH_COMMIT_EMAIL}"),
            "commit",
            "-qam",
            "chore(sdh-sync): sync shared files",
            "-m",
            "SDH-Participant: owner",
        ],
    );
    g(dir, &["push", "-q", "origin", "dev"]);
    let old = w.fx.remote_rev("dev").unwrap();
    let follower = &w.fx.helper_dir;
    let pull = || g(follower, &["pull", "-q", "--ff-only", "origin", "dev"]);
    pull();
    assert_eq!(
        g(follower, &["show", &format!("HEAD:{todo_path}")]),
        accepted.trim()
    );
    assert!(w.fx.remote_file("dev", PROTOCOL_PATH).is_none());
    let rel = encoded_ledger_path("docs/InOutBox/registry/nested/peer.md").unwrap();
    let residue = [
        (PROTOCOL_PATH, render_protocol("2025-01-01T00:00:00Z", &old)),
        (
            rel.as_str(),
            r#"{"format":1,"file":"docs/InOutBox/registry/nested/peer.md","entries":{}}"#.into(),
        ),
    ];
    let candidate = commit_files_onto_rev(
        &gb(),
        dir,
        &old,
        &residue
            .iter()
            .map(|(p, s)| FileChange {
                rel_path: (*p).into(),
                content: Some(FileContent::Bytes(s.as_bytes().to_vec())),
            })
            .collect::<Vec<_>>(),
        "chore(sdh-sync): activate UTC chronology\n\nSDH-Participant: owner",
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
    .unwrap()
    .unwrap();
    for (p, s) in &residue {
        write(dir, p, s);
    }
    write(dir, &rel, "unknown file in activation slot");
    write(dir, "private-wip.txt", "staged");
    g(dir, &["add", "private-wip.txt"]);
    write(dir, "private-wip.txt", "unstaged");

    w.auto_activate = true;
    let refused = w.sync_owner();
    assert_eq!(w.fx.remote_rev("dev").as_deref(), Some(old.as_str()));
    assert!(
        refused
            .errors
            .iter()
            .any(|i| format!("{i:?}").contains(&rel)),
        "unexpected diagnostics: {:?}",
        refused.errors
    );
    assert_eq!(
        fs::read_to_string(dir.join(&rel)).unwrap(),
        "unknown file in activation slot"
    );
    write(dir, &rel, &residue[1].1);

    let reported = w.sync_owner();
    let activated = w.fx.remote_rev("dev").unwrap();
    assert_ne!(activated, old, "{:?}", reported.errors);
    assert_ne!(
        activated, candidate,
        "the abandoned tree must not be adopted"
    );
    assert_eq!(g(dir, &["show", "-s", "--format=%P", &activated]), old);
    assert!(w.fx.remote_file("dev", PROTOCOL_PATH).is_some());
    let repaired = w.fx.remote_file("dev", todo_path).unwrap();
    assert!(!repaired.contains("v1.24.0"), "{repaired}");
    assert!(!repaired.contains("Stale note"), "{repaired}");
    let clock = crate::sync::edit_clocks::ledger_path(todo_path);
    let ledger = crate::sync::edit_clocks::ClockLedger::parse_at(
        w.fx.remote_file("dev", &clock).unwrap().as_bytes(),
        &clock,
    )
    .unwrap();
    let tombstone = ledger.get("h:v1.24.0").unwrap();
    assert!(tombstone.del);
    assert_eq!(tombstone.t, start + 20);
    pull();
    assert_eq!(g(follower, &["rev-parse", "HEAD"]), activated);
    assert_eq!(
        g(follower, &["show", &format!("HEAD:{todo_path}")]),
        repaired.trim()
    );
    assert_eq!(
        g(follower, &["show", &format!("HEAD:{clock}")]),
        w.fx.remote_file("dev", &clock).unwrap().trim(),
    );
    assert!(w.fx.remote_file("dev", &rel).is_none());
    assert_eq!(g(dir, &["show", ":private-wip.txt"]), "staged");
    assert_eq!(
        fs::read_to_string(dir.join("private-wip.txt")).unwrap(),
        "unstaged"
    );
    let backup = fs::read_dir(dir.join(".git"))
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("sdh-activation-retry-")
        })
        .expect("activation artifacts preserved");
    for (p, s) in &residue {
        assert_eq!(
            fs::read(backup.path().join(p)).unwrap(),
            s.as_bytes(),
            "{p}"
        );
    }
    let recovered = settle_fixture_history_recovery(&w);
    assert_eq!(w.fx.remote_file("dev", todo_path).unwrap(), repaired);
    w.sync_owner();
    assert_eq!(w.fx.remote_rev("dev").as_deref(), Some(recovered.as_str()));
    pull();
    assert_eq!(g(follower, &["rev-parse", "HEAD"]), recovered);

    // A newer hand-authored re-add must win. Publish the owner's updated
    // version with it so this fixture also enters the active repair path.
    write(dir, todo_path, accepted);
    let version_rel = ".sdh/app-versions/owner.json";
    write(dir, version_rel, "{\"app_version\":\"1.25.2\"}\n");
    g(dir, &["add", todo_path, version_rel]);
    g(
        dir,
        &[
            "commit",
            "--only",
            "-qm",
            "re-add historical note explicitly",
            &git_date(30),
            "--",
            todo_path,
            version_rel,
        ],
    );
    g(dir, &["push", "-q", "origin", "dev"]);
    let readded = w.fx.remote_rev("dev").unwrap();
    let pass = w.sync_owner();
    assert_ne!(
        w.fx.remote_rev("dev").as_deref(),
        Some(readded.as_str()),
        "{:?}",
        pass.errors
    );
    let clock_bytes = w.fx.remote_file("dev", &clock).unwrap();
    let replay =
        crate::sync::edit_clocks::ClockLedger::parse_at(clock_bytes.as_bytes(), &clock).unwrap();
    let readd = replay.get("h:v1.24.0").unwrap();
    assert!(!readd.del);
    assert_eq!(readd.t, start + 30);
    assert!(w
        .fx
        .remote_file("dev", todo_path)
        .unwrap()
        .contains("Stale note"));
    pull();
    assert_eq!(
        g(follower, &["show", &format!("HEAD:{todo_path}")]),
        accepted.trim()
    );
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn disputed_initial_req_keeps_both_branches_while_a_new_req_reaches_the_other_checkout() {
    use crate::sync::autocommit::{SDH_COMMIT_EMAIL, SDH_COMMIT_NAME};
    use crate::sync::edit_clocks::PROTOCOL_PATH;
    let mut w = World::new();
    w.auto_activate = false;
    let fx = &w.fx;
    let git = gb();
    let a = &fx.main_dir;
    let b = &fx.helper_dir;
    let old = "docs/InOutBox/inbox/client/REQ-018_old.md";
    let reply = "docs/InOutBox/inbox/client/REQ-018_old.response.md";
    let new = "docs/InOutBox/inbox/client/REQ-191_new.md";
    let independent = "docs/InOutBox/outbox/second/REQ-018_old.md";
    let old_delivery = "docs/InOutBox/inbox/client/REQ-190_carried.md";
    let api = "docs/microservice-api/router/admin.md";
    let commit = |dir: &Path, subject: &str, login: Option<&str>| {
        g(dir, &["add", "-f", "--", "docs"]);
        let msg = login.map_or_else(
            || subject.to_string(),
            |l| format!("{subject}\n\nSDH-Participant: {l}"),
        );
        g(
            dir,
            &[
                "-c",
                &format!("user.name={SDH_COMMIT_NAME}"),
                "-c",
                &format!("user.email={SDH_COMMIT_EMAIL}"),
                "commit",
                "-qm",
                &msg,
            ],
        );
    };
    write(a, api, "legacy mirror\n");
    write(a, "docs/my_api/client.md", "not a mirror\n");
    commit(a, "chore(sdh-sync): sync cross-repo files", None);
    configure_shared_mode(&fx.main_db, &git, fx.main_repo, true, true).unwrap();
    write(
        a,
        ".sdh/requests/helper.json",
        r#"{"login":"helper","branch":"helper-dev"}"#,
    );
    approve_join_request(&fx.main_db, Some(&git), fx.main_repo, "helper").unwrap();
    let transport = "chore(sdh-sync): sync shared files";
    write(a, old, "old\n");
    commit(a, transport, Some("owner"));
    g(a, &["push", "-q", "origin", "dev"]);
    g(b, &["fetch", "-q", "origin"]);
    g(b, &["merge", "-q", "--ff-only", "origin/dev"]);
    fs::remove_file(b.join(old)).unwrap();
    commit(b, transport, Some("helper"));
    write(a, reply, "answer\n");
    commit(a, transport, Some("owner"));
    for (dir, branch) in [(a, "dev"), (b, "helper-dev")] {
        write(dir, old_delivery, "already delivered\n");
        commit(
            dir,
            "chore(sdh-sync): deliver pending requirements",
            Some("owner"),
        );
        g(dir, &["push", "-q", "origin", branch]);
    }
    let _writer = fixture_writer_version_guard("1.26.2");
    let owner = || maintain_chronology(&fx.main_db, &git, fx.main_repo);
    let helper = || maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
    let client_root = fx._tmp.path().join("client");
    fs::create_dir(&client_root).unwrap();
    let client = fx
        .main_db
        .insert_local_repository(
            client_root.to_str().unwrap(),
            "client",
            Some(fx.project_id),
            Some("client"),
        )
        .unwrap();
    fx.main_db.bump_repo_id(client.id);
    write(
        &client_root,
        "docs/InOutBox/outbox/api/REQ-018_old.md",
        "not authoritative\n",
    );
    write(
        &client_root,
        "docs/InOutBox/outbox/api/REQ-018_old.impl.md",
        "",
    );
    write(
        &client_root,
        "docs/InOutBox/outbox/api/REQ-191_new.md",
        "independent\n",
    );
    let resume = || {
        resume_verified_projects(
            &fx.main_db,
            fx.main_repo,
            Some(w.owner_home.path().to_path_buf()),
        )
    };
    let result = w.sync_owner();
    assert_eq!(fs::read_to_string(a.join(old)).unwrap(), "old\n");
    assert!(!resume());
    assert!(fx.remote_file("dev", new).is_none());
    owner();
    helper();
    helper();
    owner();
    assert!(
        fx.remote_file("dev", PROTOCOL_PATH).is_some(),
        "{:?}",
        maintenance_status(&fx.main_db, fx.main_repo)
    );
    owner();
    owner();
    helper();
    let check = || {
        assert_eq!(fx.remote_file("dev", old).as_deref(), Some("old\n"));
        assert_eq!(fx.remote_file("dev", reply).as_deref(), Some("answer\n"));
        assert!(fx.remote_file("helper-dev", old).is_none());
        assert!(fx.remote_file("helper-dev", reply).is_none());
        assert!(!b.join(old).exists() && !b.join(reply).exists());
        for branch in ["dev", "helper-dev"] {
            let files = g(
                &fx.origin,
                &[
                    "ls-tree",
                    "-r",
                    "--name-only",
                    branch,
                    "--",
                    ".sdh/edit-clocks",
                ],
            );
            for path in [old, reply, "docs/InOutBox/inbox/client/REQ-018_old.impl.md"] {
                for journal in crate::sync::edit_clocks::ledger_locations(path) {
                    assert!(!files.lines().any(|p| p == journal), "{branch}: {journal}");
                }
            }
            assert_eq!(
                fx.remote_file(branch, old_delivery).as_deref(),
                Some("already delivered\n")
            );
            assert_eq!(
                fx.remote_file(branch, api).as_deref(),
                Some("legacy mirror\n")
            );
        }
    };
    check();
    assert!(
        resume(),
        "{result:?}; {:?}",
        maintenance_status(&fx.main_db, fx.main_repo)
    );
    assert!(!resume(), "the project continuation is consumed once");
    assert_eq!(fs::read_to_string(a.join(old)).unwrap(), "old\n");
    assert!(client_root
        .join("docs/InOutBox/outbox/api/REQ-018_old.impl.md")
        .exists());
    for branch in ["dev", "helper-dev"] {
        assert_eq!(
            fx.remote_file(branch, new).as_deref(),
            Some("independent\n"),
            "{result:?}; {:?}",
            maintenance_status(&fx.main_db, fx.main_repo)
        );
    }
    helper();
    assert_eq!(fs::read_to_string(b.join(new)).unwrap(), "independent\n");
    check();
    write(b, independent, "a different peer and direction\n");
    let result = w.sync_helper();
    assert!(result.errors.is_empty(), "{result:?}");
    for branch in ["helper-dev", "dev"] {
        assert_eq!(
            fx.remote_file(branch, independent).as_deref(),
            Some("a different peer and direction\n"),
            "{branch}: {result:?}"
        );
    }
    check();
    w.sync_owner();
    check();
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn queued_req_confirmation_closes_only_after_recipient_verification() {
    use super::local_req_closure::{confirm, ConfirmOutcome};

    let mut w = World::new();
    w.auto_activate = false;
    let fx = &w.fx;
    let db = &fx.main_db;
    let root = fx._tmp.path().join("client");
    fs::create_dir(&root).unwrap();
    let client = db
        .insert_local_repository(
            root.to_str().unwrap(),
            "client",
            Some(fx.project_id),
            Some("client"),
        )
        .unwrap();
    let client_id = db.bump_repo_id(client.id);
    w.owner_shares();
    let client = db.get_repository(client_id).unwrap();
    let recipient = db.get_repository(fx.main_repo).unwrap();
    let name = "REQ-141_exact.md";
    let inbox = "docs/InOutBox/inbox/client/REQ-141_exact.md";
    let outbox = "docs/InOutBox/outbox/api/REQ-141_exact.md";
    write(&root, outbox, "confirmed revision\n");
    write(&fx.main_dir, inbox, "confirmed revision\n");
    g(&fx.main_dir, &["add", "-f", inbox]);
    g(&fx.main_dir, &["commit", "-qm", "publish exact REQ"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    assert_eq!(
        confirm(db, &client, &recipient, name),
        Ok(ConfirmOutcome::Queued)
    );
    assert_eq!(
        fx.remote_file("dev", inbox).as_deref(),
        Some("confirmed revision\n")
    );
    assert!(root.join(outbox).exists());

    assert!(
        fixture_activate_chronology(db, &gb(), fx.main_repo)
            .unwrap()
            .pushed
    );
    settle_fixture_history_recovery(&w);
    w.sync_owner();
    assert_eq!(fx.remote_file("dev", inbox), None);
    assert!(!root.join(outbox).exists());
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn req_close_survives_a_rejected_shared_publication_and_keeps_other_lanes() {
    use crate::sync::edit_clocks::{ledger_locations, ClockEntry, ClockLedger, FILE_KEY};

    let mut w = World::new();
    w.auto_activate = false;
    let fx = &w.fx;
    let root = &fx.main_dir;
    let sender_root = tempfile::tempdir().unwrap();
    let sender = sender_root.path();
    let body = "REQ-141_exact.md";
    let response = "REQ-141_exact.response.md";
    let marker = "REQ-141_exact.impl.md";
    let unified = "docs/InOutBox/inbox/client";
    let legacy = "docs/client-requirements/client";
    let sender_out = "docs/InOutBox/outbox/api";
    let sender_legacy = "docs/backend-requirements";
    let copies: Vec<_> = [unified, legacy]
        .into_iter()
        .flat_map(|dir| [body, response, marker].map(move |f| format!("{dir}/{f}")))
        .collect();
    let act = |dir: &Path, name: &str, bytes: &str| write(dir, name, bytes);
    for (index, path) in copies.iter().enumerate() {
        act(
            root,
            path,
            ["original sender revision\n", "approved\n", ""][index % 3],
        );
    }
    let neighbors = [
        (
            "docs/InOutBox/inbox/unrelated/REQ-141_exact.md",
            "different sender\n",
        ),
        (
            "docs/InOutBox/inbox/unrelated/REQ-141_exact.response.md",
            "other reply\n",
        ),
        (
            "docs/InOutBox/inbox/unrelated/REQ-141_exact.impl.md",
            "other marker\n",
        ),
        ("docs/InOutBox/inbox/client/NOTE-142_keep.md", "note\n"),
        (
            "docs/InOutBox/inbox/client/HANDOFF-143_keep.md",
            "handoff\n",
        ),
        ("docs/InOutBox/pact/client/PACT-144_keep.md", "pact\n"),
        (
            "docs/InOutBox/inbox/client/ANNOUNCE-145_keep.md",
            "announce\n",
        ),
        ("docs/InOutBox/registry/client.md", "registry\n"),
        (
            "docs/client-requirements/client/registry.md",
            "legacy registry\n",
        ),
    ];
    for (path, data) in neighbors {
        act(root, path, data);
    }
    g(root, &["add", "-f", unified, legacy, "docs/InOutBox"]);
    g(root, &["commit", "-qm", "receipts and stale mirrors"]);
    g(root, &["push", "-q", "origin", "dev"]);
    // Settle shared topology before starting the close transaction.
    // Attaching the sender checkout later is local configuration only.
    let client = fx
        .main_db
        .upsert_repository("Owner/client", None, None, None, None, None)
        .map(|r| fx.main_db.bump_repo_id(r.id))
        .unwrap();
    fx.main_db
        .assign_repository(client, Some(fx.project_id), Some("client"))
        .unwrap();
    w.join();
    assert!(
        fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo)
            .unwrap()
            .pushed
    );
    settle_fixture_history_recovery(&w);
    let independent = [
        (format!("{unified}/{body}"), "independent revision\n"),
        (format!("{unified}/{response}"), "independent answer\n"),
        (format!("{unified}/{marker}"), "independent marker\n"),
    ];
    let helper = &fx.helper_dir;
    g(helper, &["pull", "-q", "--ff-only", "origin", "helper-dev"]);
    for (path, data) in &independent {
        act(helper, path, data);
    }
    let independent_paths: Vec<_> = independent.iter().map(|(path, _)| path.as_str()).collect();
    let mut commit = vec!["commit", "-qm", "author independent REQ revision", "--"];
    commit.extend(&independent_paths);
    g(helper, &commit);
    g(helper, &["push", "-q", "origin", "helper-dev"]);
    w.sync_owner(); // let ordinary chronology prove the independent author delta
    let clock_at = |branch: &str, path: &str| -> Option<ClockEntry> {
        ledger_locations(path)
            .filter_map(|p| {
                fx.remote_file(branch, &p)
                    .map(|content| ClockLedger::parse_at(content.as_bytes(), &p).unwrap())
            })
            .reduce(|a, b| a.merge(&b))
            .and_then(|l| l.get(FILE_KEY).cloned())
    };
    let independent_clock = clock_at("helper-dev", &independent[0].0).unwrap();
    assert!(!independent_clock.del);
    g(sender, &["init", "-qb", "own"]);
    configure(sender);
    act(
        sender,
        &format!("{sender_out}/{body}"),
        "original sender revision\n",
    );
    act(sender, &format!("{sender_out}/{response}"), "approved\n");
    act(sender, &format!("{sender_out}/{marker}"), "");
    act(
        sender,
        &format!("{sender_legacy}/{body}"),
        "original sender revision\n",
    );
    act(sender, &format!("{sender_legacy}/{response}"), "approved\n");
    g(sender, &["add", "-f", "."]);
    g(
        sender,
        &[
            "commit",
            "-qm",
            "sender explicitly closes its exact request",
        ],
    );
    let sender_time = g(sender, &["show", "-s", "--format=%at", "HEAD"])
        .parse::<i64>()
        .unwrap();
    assert!(
        independent_clock.t <= sender_time,
        "the other revision must predate the effective close stamp"
    );
    fx.main_db
        .set_repo_local_path(client, sender.to_str())
        .unwrap();
    act(root, "staged-unrelated.txt", "keep\n");
    g(root, &["add", "staged-unrelated.txt"]);

    let deny = fx.origin.join("hooks/pre-receive");
    fs::write(&deny, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&deny, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let before = fx.remote_rev("dev");
    let closed = w.sync_owner();
    assert!(
        closed.auto_closed.iter().any(|n| n == body),
        "{:?}",
        closed.errors
    );
    assert!(!sender.join(sender_out).join(marker).exists());
    for dir in [sender_out, sender_legacy] {
        for file in [body, response] {
            assert!(
                !sender.join(dir).join(file).exists(),
                "{dir}/{file} must be pruned as an exact duplicate"
            );
        }
    }
    assert_eq!(
        fs::read_to_string(root.join(unified).join(body))
            .ok()
            .as_deref(),
        Some(independent[0].1),
        "closing the original revision must not touch the genuine branch edit"
    );
    assert_eq!(
        fx.remote_rev("dev"),
        before,
        "receive hook rejected publication"
    );
    assert_eq!(
        g(root, &["diff", "--cached", "--name-only"]),
        "staged-unrelated.txt"
    );

    fs::remove_file(&deny).unwrap();
    for _ in 0..2 {
        w.sync_owner();
        w.sync_helper();
    }
    let receipt_key = format!("req-close/v1/{client}/{}", fx.main_repo);
    assert_eq!(
        fx.main_db.get_setting(&receipt_key).unwrap(),
        None,
        "the independent revision must not hold the original receipt open"
    );
    for branch in ["dev", "helper-dev"] {
        for path in &copies {
            if let Some((_, data)) = independent.iter().find(|(p, _)| p == path) {
                assert_eq!(
                    fx.remote_file(branch, path).as_deref().map(str::trim),
                    Some(data.trim()),
                    "{branch}:{path} is a separate body revision or its companion",
                );
                continue;
            }
            assert_eq!(fx.remote_file(branch, path), None, "{branch}:{path}");
            assert!(
                clock_at(branch, path).is_some_and(|e| e.del),
                "{branch}:{path} needs a tombstone"
            );
        }
        for (path, data) in neighbors {
            assert_eq!(
                fx.remote_file(branch, path).as_deref().map(str::trim),
                Some(data.trim()),
                "{branch}:{path}"
            );
        }
    }
    let settled = ["dev", "helper-dev"].map(|branch| fx.remote_rev(branch));
    assert_eq!(
        clock_at("helper-dev", &independent[0].0),
        Some(independent_clock)
    );
    let pass = w.sync_owner();
    let after = ["dev", "helper-dev"].map(|branch| fx.remote_rev(branch));
    assert_eq!(
        after,
        settled,
        "settled close must not publish repairs on either branch: {:?}; changes: {:?}",
        pass.errors,
        settled
            .iter()
            .zip(&after)
            .filter_map(|(before, after)| before.as_ref().zip(after.as_ref()))
            .map(|(before, after)| (
                g(
                    &fx.origin,
                    &["log", "--format=%s", &format!("{before}..{after}")]
                ),
                g(&fx.origin, &["diff", "--name-status", before, after]),
            ))
            .collect::<Vec<_>>(),
    );
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn owner_accepts_a_later_manual_revert_but_repairs_an_sdh_transport_copy() {
    use crate::git_sync::{commit_files_onto_rev, FileChange, FileContent};
    use crate::sync::autocommit::{SDH_COMMIT_EMAIL, SDH_COMMIT_NAME};
    use crate::sync::edit_clocks::ClockLedger;
    let mut w = World::new();
    w.auto_activate = false;
    w.owner_shares();
    let fx = &w.fx;
    let d = &fx.main_dir;
    let rel = "docs/todo.md";
    let clock = ".sdh/edit-clocks/docs--todo.md.json";
    let old = todo(&["T-000001"]);
    let new = old.replace("| open |", "| review |");
    assert_ne!(old, new);
    assert!(
        fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo)
            .unwrap()
            .pushed
    );
    let start = chrono::Utc::now().timestamp();
    let publish_manual = |text: &str, subject: &str, offset: i64| {
        write(d, rel, text);
        let date = format!("--date=@{} +0000", start + offset);
        g(d, &["commit", "-qm", subject, &date, "--", rel]);
        g(d, &["push", "-q", "origin", "dev"]);
        fx.remote_rev("dev").unwrap()
    };
    publish_manual(&new, "mark ready for review", 10);
    let honest = publish_manual(&old, "reopen by hand", 20);
    let pass = w.sync_owner();
    let parent = fx.remote_rev("dev").unwrap();
    assert_ne!(parent, honest, "{:?}", pass.errors);
    let stamp = fx.remote_file("dev", clock).unwrap();
    let journal = ClockLedger::parse_at(stamp.as_bytes(), clock).unwrap();
    let status = journal.get("r:T-000001.f4").unwrap();
    assert_eq!(status.t, start + 20);
    g(d, &["pull", "-q", "--ff-only", "origin", "dev"]);
    let stale = commit_files_onto_rev(
        &gb(),
        d,
        &parent,
        &[FileChange {
            rel_path: rel.into(),
            content: Some(FileContent::Bytes(new.as_bytes().into())),
        }],
        "chore(sdh-sync): sync shared files\n\nSDH-Participant: owner",
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
    .unwrap()
    .unwrap();
    g(
        d,
        &["push", "-q", "origin", &format!("{stale}:refs/heads/dev")],
    );
    let pass = w.sync_owner();
    assert_eq!(
        fx.remote_file("dev", rel).unwrap().trim(),
        old.trim(),
        "{:?}",
        pass.errors
    );
    g(&fx.origin, &["merge-base", "--is-ancestor", &stale, "dev"]);
    let repaired = fx.remote_rev("dev");
    w.sync_owner();
    assert_eq!(fx.remote_rev("dev"), repaired);
    assert_eq!(fx.main_status(), None);
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn merge_installs_the_clocked_tree_when_the_remote_bytes_equal_base() {
    use crate::sync::{
        clock_stamp::{stamp_file_delta, stamp_whole_file_change},
        edit_clocks::{ledger_file_name, render_protocol, ClockLedger, CLOCKS_DIR},
        merge_by_id::SharedFileKind,
    };
    let w = World::new();
    let fx = &w.fx;
    let d = &fx.main_dir;
    crate::merge_driver::register_merge_driver(&gb(), d).unwrap();
    arm_driver(d);
    let rel = "docs/todo.md";
    let artifact = "docs/InOutBox/outbox/api/REQ-001.md";
    let old = todo(&["T-000001"]);
    let review = old.replace("| open |", "| review |");
    let renamed = review.replace("task T-000001", "renamed");
    let persist = |p: &str, l: &ClockLedger| {
        write(
            d,
            &format!("{CLOCKS_DIR}/{}", ledger_file_name(p)),
            &l.serialize().unwrap(),
        )
    };
    let mut base = ClockLedger::new(rel);
    let mut receipt = ClockLedger::new(artifact);
    stamp_file_delta(SharedFileKind::Todo, "", &old, &mut base, 100, "baseline");
    stamp_whole_file_change(None, Some(b"initial"), &mut receipt, 100, "baseline");
    write(d, rel, &old);
    write(d, artifact, "initial");
    persist(rel, &base);
    persist(artifact, &receipt);
    write(
        d,
        ".sdh/protocol.json",
        &render_protocol("2026-11-28T00:00:00Z", &g(d, &["rev-parse", "HEAD"])),
    );
    write(
        d,
        ".gitattributes",
        "docs/todo.md merge=sdh\n.sdh/edit-clocks/*.json merge=sdhclocks\n",
    );
    g(d, &["add", "-f", rel, artifact, ".sdh", ".gitattributes"]);
    g(d, &["commit", "-qm", "open"]);
    let fork = g(d, &["rev-parse", "HEAD"]);
    let mut local_log = base.clone();
    stamp_file_delta(
        SharedFileKind::Todo,
        &old,
        &renamed,
        &mut local_log,
        200,
        "owner",
    );
    persist(rel, &local_log);
    write(d, rel, &renamed);
    let mut deleted = receipt.clone();
    stamp_whole_file_change(Some(b"initial"), None, &mut deleted, 200, "owner");
    persist(artifact, &deleted);
    g(d, &["rm", "-q", artifact]);
    g(d, &["commit", "-qam", "local edit and deletion"]);
    let local = g(d, &["rev-parse", "HEAD"]);
    g(d, &["switch", "-qc", "reader", &fork]);
    write(d, rel, &review);
    write(d, artifact, "edited");
    stamp_file_delta(
        SharedFileKind::Todo,
        &old,
        &review,
        &mut base,
        240,
        "reader",
    );
    stamp_whole_file_change(
        Some(b"initial"),
        Some(b"edited"),
        &mut receipt,
        240,
        "reader",
    );
    persist(rel, &base);
    persist(artifact, &receipt);
    g(d, &["commit", "-qam", "edit"]);
    write(d, rel, &old);
    write(d, artifact, "initial");
    stamp_file_delta(
        SharedFileKind::Todo,
        &review,
        &old,
        &mut base,
        300,
        "reader",
    );
    stamp_whole_file_change(
        Some(b"edited"),
        Some(b"initial"),
        &mut receipt,
        300,
        "reader",
    );
    persist(rel, &base);
    persist(artifact, &receipt);
    g(d, &["commit", "-qam", "deliberate return to base bytes"]);
    let remote = g(d, &["rev-parse", "HEAD"]);
    g(d, &["update-ref", "refs/remotes/origin/dev", &remote]);
    g(d, &["switch", "-q", "dev"]);
    let out = merge_shared_upstream(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert_eq!(out.outcome, "merged");
    assert_eq!(
        g(d, &["show", "-s", "--format=%P", "HEAD"]),
        format!("{local} {remote}")
    );
    assert_eq!(
        g(d, &["show", &format!("HEAD:{rel}")]),
        renamed.replace("| review |", "| open |").trim()
    );
    assert_eq!(g(d, &["show", &format!("HEAD:{artifact}")]), "initial");
    assert!(g(d, &["status", "--porcelain"]).is_empty());
}

/// The legacy test activation writes chronology 1. Finish its one-time
/// conversion before pinning a settled ref.
fn settle_fixture_history_recovery(w: &World) -> String {
    use crate::sync::edit_clocks::{
        parse_protocol, CHRONOLOGY_VERSION, PROTOCOL_PATH, RECOVERED_CHRONOLOGY_VERSION,
    };

    let fx = &w.fx;
    let current = || {
        parse_protocol(fx.remote_file("dev", PROTOCOL_PATH).unwrap().as_bytes())
            .unwrap()
            .chronology
    };
    if current() == CHRONOLOGY_VERSION {
        let before = fx.remote_rev("dev").unwrap();
        let pass = w.sync_owner();
        let after = fx.remote_rev("dev").unwrap();
        assert_eq!(current(), RECOVERED_CHRONOLOGY_VERSION, "{:?}", pass.errors);
        assert_eq!(g(&fx.origin, &["rev-parse", &format!("{after}^")]), before);
    }
    assert_eq!(current(), RECOVERED_CHRONOLOGY_VERSION);
    let recovered = fx.remote_rev("dev").unwrap();
    let root = &fx.main_dir;
    g(root, &["fetch", "-q", "origin"]);
    g(root, &["merge", "-q", "--ff-only", "origin/dev"]);
    assert_eq!(g(root, &["rev-parse", "HEAD"]), recovered);
    recovered
}

fn check_parked_todo_transport(dirty_private: bool) {
    use crate::git_sync::{
        commit_files_onto_rev, push_refs_checked, FileChange, FileContent, PushOutcome,
    };
    use crate::sync::autocommit::{SDH_COMMIT_EMAIL, SDH_COMMIT_NAME};
    use crate::sync::edit_clocks::{
        ledger_path, parse_protocol, ClockLedger, CHRONOLOGY_VERSION, COMPACT_CHRONOLOGY_VERSION,
        PROTOCOL_PATH,
    };

    const REL: &str = "docs/todo.md";
    let mut w = World::new();
    w.auto_activate = false;
    let fx = &w.fx;
    let owner = &fx.main_dir;
    let writer = &fx.helper_dir;
    w.owner_shares();
    write(
        owner,
        ".sdh/requests/helper.json",
        r#"{"login":"helper","branch":"helper-dev"}"#,
    );
    approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
    w.sync_helper();
    w.sync_owner();
    g(writer, &["config", "user.name", "Participant"]);
    let start = chrono::Utc::now().timestamp();
    let task = task_line("T-500019", "Постоянный журнал локальных операций", "open");
    let media = task_line("T-000013", "Локальные медиа-инструменты", "open");
    let media_goal = "Цель к 1.0 по владельцу: локальные медиа-инструменты.\n\n";
    let old_slot =
        "## v0.6.0 — агентский кодинг, часть 3: терминал и оболочки (владелец 2026-11-23)\n\n";
    let new_slot =
        "## v0.7.0 — агент: журнал операций и фоновые процессы (владелец 2026-12-02)\n\n";
    let goal = "## v1.0.0 — базовый AI-кодинг и генерация медиа (цель владельца 2026-11-04)\n\n";
    let old_note = "Слот релиза перенесён.\n\n";
    let original = format!("# Todo\n\n{old_slot}{old_note}{task}\n{new_slot}{goal}");
    let media_edit = format!("{original}{media_goal}{media}");
    let moved = media_edit
        .replace(&format!("{old_slot}{old_note}{task}\n"), old_slot)
        .replace(new_slot, &format!("{new_slot}{task}\n"));
    let manual = |dir: &Path, text: &str, message: &str, offset| {
        write(dir, REL, text);
        g(dir, &["add", "-f", REL]);
        let date = format!("--date=@{} +0000", start + offset);
        g(dir, &["commit", "-qm", message, &date, "--", REL]);
        g(dir, &["rev-parse", "HEAD"])
    };
    let join_published_helper = |dir: &Path| {
        g(
            dir,
            &[
                "merge",
                "-q",
                "-s",
                "ours",
                "--no-edit",
                "origin/helper-dev",
            ],
        );
    };
    g(owner, &["fetch", "-q", "origin"]);
    join_published_helper(owner);
    manual(owner, &original, "establish original slots", 1);
    g(owner, &["push", "-q", "origin", "dev"]);
    assert!(
        fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo)
            .unwrap()
            .pushed
    );
    g(owner, &["pull", "-q", "--ff-only", "origin", "dev"]);
    let base = g(owner, &["rev-parse", "HEAD"]);
    assert_eq!(
        parse_protocol(fx.remote_file("dev", PROTOCOL_PATH).unwrap().as_bytes())
            .unwrap()
            .chronology,
        CHRONOLOGY_VERSION,
    );
    let clock = ledger_path(REL);
    let service = |dir: &Path, parent: &str, text: &str| {
        commit_files_onto_rev(
            &gb(),
            dir,
            parent,
            &[FileChange {
                rel_path: REL.into(),
                content: Some(FileContent::Bytes(text.as_bytes().into())),
            }],
            "chore(sdh-sync): sync shared files\n\nSDH-Participant: helper",
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )
        .unwrap()
        .unwrap()
    };
    let parked_text = original
        .replace(old_note, "")
        .replace(new_slot, &format!("{new_slot}{old_note}"));
    let parked = service(owner, &base, &parked_text);
    let media_parent = manual(
        owner,
        &media_edit,
        "add independent local media goal and task",
        2,
    );
    g(owner, &["push", "-q", "origin", "dev"]);
    let detached_text = parked_text.replace(goal, &format!("{goal}{media_goal}{media}"));
    let detached = service(owner, &media_parent, &detached_text);
    assert_eq!(g(owner, &["show", "-s", "--format=%P", &parked]), base);
    assert_eq!(
        g(owner, &["show", "-s", "--format=%P", &detached]),
        media_parent
    );
    assert_eq!(
        g(owner, &["rev-parse", &format!("{parked}:{clock}")]),
        g(owner, &["rev-parse", &format!("{detached}:{clock}")]),
        "the two service trees carry the exact same journal blob"
    );
    assert_eq!(
        g(owner, &["diff", "--name-only", &base, &media_parent]),
        REL
    );
    assert_eq!(g(owner, &["diff", "--name-only", &parked, &detached]), REL);
    g(owner, &["switch", "-q", "-C", "dev", &parked]);
    let push = push_refs_checked(
        &gb(),
        owner,
        "origin",
        &[(&detached, "dev", Some(&media_parent))],
    )
    .unwrap();
    assert!(matches!(push.as_slice(), [(_, PushOutcome::Pushed)]));
    assert_eq!(g(owner, &["rev-parse", "HEAD"]), parked);
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(detached.as_str()));
    assert!(!g_may_fail(&fx.origin, &["cat-file", "-e", &parked])
        .status
        .success());
    let raw = Command::new("git")
        .current_dir(owner)
        .args(["merge-tree", "--write-tree", "HEAD", &detached])
        // As production does: Git 2.38 has no %S/%X/%Y driver labels.
        .env(format!("GITHEAD_{detached}"), &detached)
        .output()
        .unwrap();
    assert!(
        !raw.status.success()
            && String::from_utf8_lossy(&raw.stderr).contains("identical journals"),
        "{raw:?}"
    );
    g(writer, &["fetch", "-q", "origin"]);
    g(writer, &["switch", "-q", "--detach", &media_parent]);
    join_published_helper(writer);
    g(writer, &["switch", "-q", "-C", "helper-dev"]);
    assert_eq!(g(writer, &["show", "HEAD:docs/todo.md"]), media_edit.trim());
    // The divergent, unstamped legacy transport copies intentionally have
    // identical journals. A recovered checkout rejects that fixture at its
    // input proof. Keep a real 1.25.2 writer in this historical scenario.
    let version = ".sdh/app-versions/helper.json";
    write(writer, version, "{\"app_version\":\"1.25.2\"}\n");
    g(writer, &["add", "-f", version]);
    g(
        writer,
        &["commit", "-qm", "declare historical helper writer"],
    );
    let newer = manual(writer, &moved, "move journal task into v0.7.0", 3);
    g(writer, &["push", "-q", "origin", "helper-dev"]);
    // The owner kept the local sync tip while only the detached result was
    // published. Exercise both the current and the non-current recipients.
    g(owner, &["update-ref", "refs/heads/helper-dev", &parked]);
    let private = dirty_private.then(|| {
        write(owner, "private.rs", "local commit\n");
        g(owner, &["add", "private.rs"]);
        g(owner, &["commit", "-qm", "unrelated private commit"]);
        let tip = g(owner, &["rev-parse", "HEAD"]);
        write(owner, "private.rs", "staged local WIP\n");
        g(owner, &["add", "private.rs"]);
        write(owner, "private.rs", "unstaged local WIP\n");
        tip
    });
    let published = [("dev", &detached), ("helper-dev", &newer)];
    let first = w.sync_owner();
    for (branch, parent) in published {
        assert_eq!(fx.remote_rev(&format!("{branch}^")).as_ref(), Some(parent));
        let revision = format!("refs/remotes/origin/{branch}");
        assert_eq!(
            crate::git_sync::merge_attributes_at(&gb(), owner, &revision, &[REL, &clock]).unwrap(),
            format!("{REL}\0merge\0sdh\0{clock}\0merge\0sdhclocks\0").as_bytes(),
        );
        let text = fx.remote_file(branch, REL).unwrap();
        assert!(
            text.contains(&format!("{new_slot}{task}")),
            "{branch}: {text}; {:?}",
            first.errors
        );
        assert!(!text.contains(old_note.trim()), "{branch}: {text}");
        assert!(
            text.contains(media_goal) && text.contains(&media),
            "{branch}: {text}"
        );
        let ledger = fx.remote_file(branch, &clock).unwrap();
        let ledger = ClockLedger::parse_at(ledger.as_bytes(), &clock).unwrap();
        assert_eq!(ledger.get("r:T-000013").unwrap().t, start + 2);
        assert_eq!(ledger.get("r:T-500019.s").unwrap().t, start + 3);
    }
    let repaired = w.origin_refs();
    let mut local_tips = None;
    for _ in 0..2 {
        let next = w.sync_owner();
        assert!(!g_may_fail(&fx.origin, &["cat-file", "-e", &parked])
            .status
            .success());
        for branch in ["dev", "helper-dev"] {
            let name = format!("refs/heads/{branch}");
            let after = fx.remote_rev(branch).unwrap();
            let before = &repaired[&name];
            assert_eq!(
                &after,
                before,
                "{branch}: {:?}; commits: {}; changed: {}",
                next.errors,
                g(
                    &fx.origin,
                    &["log", "--format=%s %p", &format!("{before}..{after}")]
                ),
                g(&fx.origin, &["diff", "--name-status", before, &after])
            );
            let check = |p: &str| {
                assert_eq!(
                    g(owner, &["rev-parse", &format!("{branch}:{p}")]),
                    g(&fx.origin, &["rev-parse", &format!("{branch}:{p}")]),
                    "local {branch}:{p} must converge: {:?}",
                    next.errors
                );
            };
            if branch == "dev" && dirty_private {
                let private = private.as_deref().unwrap();
                assert_eq!(g(owner, &["rev-parse", "HEAD"]), private);
                assert_eq!(g(owner, &["show", ":private.rs"]), "staged local WIP");
                assert_eq!(
                    fs::read_to_string(owner.join("private.rs")).unwrap(),
                    "unstaged local WIP\n"
                );
                assert!(!g_may_fail(&fx.origin, &["cat-file", "-e", private])
                    .status
                    .success());
            } else {
                check(REL);
                check(&clock);
                assert_eq!(g(owner, &["rev-parse", &format!("{branch}^2")]), after);
            }
        }
        let refs = g(owner, &["show-ref", "--heads"]);
        if let Some(before) = &local_tips {
            assert_eq!(&refs, before, "repeated sync changed an adopted local ref");
        }
        local_tips = Some(refs);
        g(writer, &["pull", "-q", "--ff-only", "origin", "helper-dev"]);
        assert_eq!(
            g(writer, &["rev-parse", "HEAD"]),
            repaired["refs/heads/helper-dev"]
        );
    }
    g(
        &fx.origin,
        &["merge-base", "--is-ancestor", &newer, "helper-dev"],
    );
    if !dirty_private {
        let local_join = g(owner, &["rev-parse", "HEAD"]);
        let text = fs::read_to_string(owner.join(REL)).unwrap();
        let edited = text.replace(
            "Локальные медиа-инструменты |",
            "Локальные медиа-инструменты: монтаж |",
        );
        assert_ne!(edited, text);
        write(owner, REL, &edited);
        let pass = w.sync_owner();
        let local_edit = g(owner, &["rev-parse", "HEAD"]);
        let published = fx.remote_rev("dev").unwrap();
        assert_eq!(
            g(owner, &["rev-parse", "HEAD^"]),
            local_join,
            "{:?}",
            pass.errors
        );
        assert_ne!(local_edit, published);
        assert!(fx
            .remote_file("dev", REL)
            .unwrap()
            .contains("инструменты: монтаж"));
        assert!(
            !g_may_fail(&fx.origin, &["cat-file", "-e", &parked])
                .status
                .success(),
            "publishing fresh SDH edit {local_edit} leaked parked ancestor {parked} at {published}"
        );
        assert_eq!(fx.remote_rev("dev^").unwrap(), repaired["refs/heads/dev"]);
        let local_ledger = ClockLedger::parse_at(
            g(owner, &["show", &format!("{local_edit}:{clock}")]).as_bytes(),
            &clock,
        )
        .unwrap();
        let published_ledger =
            ClockLedger::parse_at(fx.remote_file("dev", &clock).unwrap().as_bytes(), &clock)
                .unwrap();
        assert_eq!(local_ledger.entries.len(), published_ledger.entries.len());
        let parent_source = |parent: &str| {
            let hash = crate::sync::edit_clocks::value_hash(format!("{parent}:{REL}").as_bytes());
            format!("w:{}", &hash[..16])
        };
        let local_source = parent_source(&local_join);
        let published_source = parent_source(&repaired["refs/heads/dev"]);
        let mut rebound = false;
        for (key, local) in &local_ledger.entries {
            let published = published_ledger.get(key).unwrap();
            assert_eq!(
                (&published.h, published.t, published.del),
                (&local.h, local.t, local.del)
            );
            if local.src == local_source {
                assert_eq!(published.src, published_source, "{key}");
                rebound = true;
            } else {
                assert_eq!(published.src, local.src, "{key}");
            }
        }
        assert!(rebound, "the owner edit must bind to its published parent");
        let delivery = w.origin_refs();
        w.sync_owner();
        let live = w.origin_refs();
        assert!(delivery.keys().eq(live.keys()));
        for (branch, after) in &live {
            let before = &delivery[branch];
            if before == after {
                continue;
            }
            assert!(matches!(
                branch.as_str(),
                "refs/heads/dev" | "refs/heads/helper-dev"
            ));
            assert_eq!(
                g(&fx.origin, &["show", "-s", "--format=%P", after]),
                *before
            );
            assert_eq!(
                g(&fx.origin, &["show", "-s", "--format=%s", after]),
                "fix(sdh-sync): recover shared edit chronology"
            );
            assert_eq!(
                g(&fx.origin, &["diff", "--name-only", before, after]),
                clock
            );
            let journal = |tip: &str| {
                ClockLedger::parse_at(
                    g(&fx.origin, &["show", &format!("{tip}:{clock}")]).as_bytes(),
                    &clock,
                )
                .unwrap()
            };
            let old = journal(before);
            let new = journal(after);
            assert_eq!(new.entries, published_ledger.entries);
            assert_eq!(old.entries.len(), new.entries.len());
            for (field, entry) in old.entries {
                let normalized = new.get(&field).unwrap();
                if normalized != &entry {
                    assert_eq!(
                        (entry.t, &entry.h, entry.del),
                        (normalized.t, &normalized.h, normalized.del)
                    );
                    assert_eq!(normalized.src, published_source);
                }
            }
        }
        g(owner, &["merge-base", "--is-ancestor", &local_edit, "HEAD"]);
        w.sync_owner();
        assert_eq!(w.origin_refs(), live);
        for branch in ["dev", "helper-dev"] {
            let published = &live[&format!("refs/heads/{branch}")];
            assert_eq!(
                g(owner, &["rev-parse", &format!("{branch}^{{tree}}")]),
                g(&fx.origin, &["rev-parse", &format!("{published}^{{tree}}")]),
                "{branch} must have adopted the proved published tree"
            );
        }
        g(owner, &["merge-base", "--is-ancestor", &local_edit, "HEAD"]);
        let local_tips = g(owner, &["show-ref", "--heads"]);
        w.sync_owner();
        assert_eq!(w.origin_refs(), live);
        assert_eq!(g(owner, &["show-ref", "--heads"]), local_tips);
    }

    // Both installations now advertise the current writer. Exercise the
    // real maintenance transition on the already recovered legacy history.
    let branches = ["dev", "helper-dev"];
    let remote_todo =
        || branches.map(|branch| g(&fx.origin, &["rev-parse", &format!("{branch}:{REL}")]));
    let winning_todo = remote_todo();
    let before_upgrade = g(owner, &["rev-parse", "HEAD"]);
    g(writer, &["pull", "-q", "--ff-only", "origin", "helper-dev"]);
    let upgraded = "{\"app_version\":\"1.25.3\"}\n";
    write(writer, version, upgraded);
    g(writer, &["add", "-f", version]);
    g(writer, &["commit", "-qm", "upgrade the historical helper"]);
    g(writer, &["push", "-q", "origin", "helper-dev"]);
    let git = gb();
    // Model the completed version rollout, including the legacy dev mirror.
    // Maintenance updates only the enrolled ref; otherwise the first normal
    // sync legitimately publishes this file and is not a steady-state pass.
    g(writer, &["fetch", "-q", "origin"]);
    let dev = fx.remote_rev("dev").unwrap();
    let mirror = commit_files_onto_rev(
        &git,
        writer,
        &dev,
        &[FileChange {
            rel_path: version.into(),
            content: Some(FileContent::Bytes(upgraded.as_bytes().to_vec())),
        }],
        "chore(sdh-sync): sync shared files\n\nSDH-Participant: helper",
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
    .unwrap()
    .unwrap();
    g(
        writer,
        &["push", "-q", "origin", &format!("{mirror}:refs/heads/dev")],
    );
    assert_eq!(fx.remote_file("dev", version).as_deref(), Some(upgraded));
    let chronology = || {
        parse_protocol(fx.remote_file("dev", PROTOCOL_PATH).unwrap().as_bytes())
            .unwrap()
            .chronology
    };
    for _ in 0..4 {
        fixture_maintain_at_version(&fx.main_db, &git, fx.main_repo, "1.25.3");
        fixture_maintain_at_version(&fx.helper_db, &git, fx.helper_repo, "1.25.3");
        let owner = maintenance_status(&fx.main_db, fx.main_repo);
        let owner_ready = if dirty_private {
            owner.phase == "checkout"
                && owner
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("without disturbing local work"))
        } else {
            owner.state == "verified"
        };
        if chronology() == COMPACT_CHRONOLOGY_VERSION
            && maintenance_status(&fx.helper_db, fx.helper_repo).state == "verified"
            && owner_ready
        {
            break;
        }
    }
    let owner_status = maintenance_status(&fx.main_db, fx.main_repo);
    let helper_status = maintenance_status(&fx.helper_db, fx.helper_repo);
    let marker = fx.remote_file("dev", PROTOCOL_PATH).unwrap();
    assert_eq!(
        chronology(),
        COMPACT_CHRONOLOGY_VERSION,
        "owner: {owner_status:?}; helper: {helper_status:?}",
    );
    assert_eq!(
        fx.remote_file("helper-dev", PROTOCOL_PATH).as_deref(),
        Some(marker.as_str()),
    );
    assert_eq!(
        remote_todo(),
        winning_todo,
        "automatic upgrade changed the recovered TODO",
    );
    assert_eq!(
        g(writer, &["rev-parse", &format!("HEAD:{REL}")]),
        winning_todo[1],
    );
    let _version = fixture_writer_version_guard("1.25.3");
    // The owner's parked helper-dev belongs to the old chronology. The first
    // sync starts it again from origin and delivers the one stale file.
    let upgraded_helper = fx.remote_rev("helper-dev").unwrap();
    w.sync_owner();
    assert!(matches!(
        g(
            &fx.origin,
            &["diff", "--name-only", &upgraded_helper, "helper-dev"]
        )
        .as_str(),
        "" | ".sdh/app-versions/owner.json"
    ));
    let settled_upgrade = w.origin_refs();
    let owner_pass = w.sync_owner();
    let helper_pass = w.sync_helper();
    eprintln!(
        "after upgrading parked TODO history: owner {owner_status:?} {:?}; helper {helper_status:?} {:?}",
        owner_pass.errors, helper_pass.errors,
    );
    assert_eq!(w.origin_refs(), settled_upgrade);
    assert_eq!(remote_todo(), winning_todo);
    if let Some(private) = private {
        assert_eq!(owner_status.phase, "checkout", "{owner_status:?}");
        assert!(
            owner_status
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("without disturbing local work")),
            "{owner_status:?}",
        );
        assert_eq!(g(owner, &["rev-parse", "HEAD"]), private);
        assert_eq!(g(owner, &["show", ":private.rs"]), "staged local WIP");
        assert_eq!(
            fs::read_to_string(owner.join("private.rs")).unwrap(),
            "unstaged local WIP\n",
        );
    } else {
        check_compact_transport_adoption(&w, &before_upgrade);
        assert_eq!(
            g(owner, &["rev-parse", &format!("HEAD:{REL}")]),
            winning_todo[0],
        );
        assert_eq!(remote_todo(), winning_todo);
    }
}

fn check_compact_transport_adoption(w: &World, before_upgrade: &str) {
    use crate::sync::edit_clocks::PROTOCOL_PATH;

    let fx = &w.fx;
    let owner = &fx.main_dir;
    let git = gb();
    let at = |rev: &str| g(owner, &["rev-parse", rev]);
    let verify = || {
        fixture_maintain_at_version(&fx.main_db, &git, fx.main_repo, "1.25.3");
        let status = maintenance_status(&fx.main_db, fx.main_repo);
        assert_eq!(status.state, "verified", "{status:?}");
    };
    let status = maintenance_status(&fx.main_db, fx.main_repo);
    assert_eq!(status.state, "verified", "{status:?}");
    let published = fx.remote_rev("dev").unwrap();
    assert_eq!(at("HEAD"), published);
    assert_eq!(at("HEAD^{tree}"), at("origin/dev^{tree}"));
    assert_eq!(
        at(&format!("HEAD:{PROTOCOL_PATH}")),
        at(&format!("origin/dev:{PROTOCOL_PATH}"))
    );
    // The parked ancestry stays on this installation, under its own ref.
    let contains = format!("--contains={before_upgrade}");
    let kept = |dir: &Path| {
        let out = g_may_fail(dir, &["for-each-ref", &contains, "refs/sdh/replaced/dev"]);
        out.status.success() && !out.stdout.is_empty()
    };
    assert!(kept(owner));
    assert!(!kept(&fx.origin));

    // Invalidate the cached proof at the same checkout binding.
    rebind_local_path(&fx.main_db, fx.main_repo, owner.to_str()).unwrap();
    verify();
    assert_eq!(at("HEAD"), published, "nothing to join for the same tip");

    // The next ordinary commit and push from this checkout. On top of a join
    // it would have moved the published transition off the owner lineage.
    write(owner, "README.md", "ordinary published change\n");
    g(owner, &["add", "README.md"]);
    g(owner, &["commit", "-qm", "ordinary published change"]);
    g(owner, &["push", "-q", "origin", "dev"]);
    let next = at("HEAD");
    for _ in 0..2 {
        verify();
        assert_eq!(at("HEAD"), next);
        assert_eq!(fx.remote_rev("dev").as_deref(), Some(next.as_str()));
    }
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn compact_maintenance_keeps_a_clean_parked_checkout_current() {
    use crate::git_sync::{commit_files_onto_rev, FileChange, FileContent};
    use crate::sync::autocommit::{SDH_COMMIT_EMAIL, SDH_COMMIT_NAME};
    use crate::sync::edit_clocks::{
        parse_protocol, COMPACT_CHRONOLOGY_VERSION, PROTOCOL_PATH, RECOVERED_CHRONOLOGY_VERSION,
    };

    let w = World::new();
    let fx = &w.fx;
    let git = gb();
    let owner = &fx.main_dir;
    let rel = "docs/todo.md";
    write(
        owner,
        rel,
        &task_line("T-000001", "Published baseline", "open"),
    );
    write(owner, ".gitignore", "");
    g(owner, &["add", "-f", rel, ".gitignore"]);
    g(owner, &["commit", "-qm", "write published baseline"]);
    g(owner, &["push", "-q", "origin", "dev"]);
    configure_shared_mode(&fx.main_db, &git, fx.main_repo, true, false).unwrap();
    let maintain = |version| fixture_maintain_at_version(&fx.main_db, &git, fx.main_repo, version);
    maintain("1.25.2");
    maintain("1.25.2");
    let protocol = fx.remote_file("dev", PROTOCOL_PATH).unwrap();
    assert_eq!(
        parse_protocol(protocol.as_bytes()).unwrap().chronology,
        RECOVERED_CHRONOLOGY_VERSION,
    );
    let baseline = fx.remote_rev("dev").unwrap();
    assert_eq!(g(owner, &["rev-parse", "HEAD"]), baseline);
    let expected_todo = g(owner, &["rev-parse", &format!("HEAD:{rel}")]);
    let parked = commit_files_onto_rev(
        &git,
        owner,
        &baseline,
        &[FileChange {
            rel_path: rel.into(),
            content: Some(FileContent::Bytes(b"Unpublished transport copy\n".to_vec())),
        }],
        "chore(sdh-sync): sync shared files\n\nSDH-Participant: owner",
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
    .unwrap()
    .unwrap();
    let before_upgrade = crate::git_sync::transport::join_published_tree(
        &git,
        owner,
        &parked,
        &baseline,
        "chore(sdh-sync): merge transport histories\n\nSDH-Participant: owner",
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
    .unwrap();
    g(owner, &["merge", "-q", "--ff-only", &before_upgrade]);
    assert!(g(owner, &["status", "--porcelain"]).is_empty());
    for _ in 0..4 {
        maintain("1.25.3");
        let marker = fx.remote_file("dev", PROTOCOL_PATH).unwrap();
        if parse_protocol(marker.as_bytes()).unwrap().chronology == COMPACT_CHRONOLOGY_VERSION
            && maintenance_status(&fx.main_db, fx.main_repo).state == "verified"
        {
            break;
        }
    }
    check_compact_transport_adoption(&w, &before_upgrade);
    assert!(!g_may_fail(&fx.origin, &["cat-file", "-e", &parked])
        .status
        .success());
    assert_eq!(
        g(owner, &["rev-parse", &format!("HEAD:{rel}")]),
        expected_todo,
    );
}

/// T-000347: with nobody pushing, an automatic pass leaves a shared project
/// alone; a teammate's push, seen in GitHub's answer, brings it back.
#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn a_settled_shared_project_rests_until_a_teammate_pushes() {
    use crate::sync::shared::quiet;

    let w = World::new();
    w.join();
    let fx = &w.fx;
    let git = gb();
    let name = fx.main_db.get_repository(fx.main_repo).unwrap().github_name;
    let name = name.unwrap();
    let ask_github = || {
        let heads = ["dev", "helper-dev"]
            .map(|branch| (branch.to_owned(), fx.remote_rev(branch).unwrap()))
            .into();
        let repo = name.clone();
        quiet::observe(
            &fx.main_db,
            vec![quiet::PublishedHeads {
                repo,
                heads: Some(heads),
                public: None,
            }],
        );
    };
    let ran = || {
        let ran = std::cell::Cell::new(false);
        let home = Some(w.owner_home.path().to_path_buf());
        maintain_chronology(&fx.main_db, &git, fx.main_repo);
        ask_github();
        super::project_sync::automatic_pass(&fx.main_db, fx.project_id, home, &|_| ran.set(true))
            .unwrap();
        arm_driver(&fx.main_dir);
        ran.get()
    };
    let settled = || (0..4).any(|_| !ran());
    assert!(ran());
    assert!(settled(), "nothing moves, so the project has to rest");
    let before = w.origin_refs();
    assert!(!ran());
    assert_eq!(w.origin_refs(), before);

    // T-000352: a large portfolio does not keep every history in memory. With
    // nothing new to repair, neither half of the sync may read one again.
    let forget = || crate::sync::shared::edit_history::fixture_forget_replays(&fx.main_dir);
    forget();
    w.sync_owner();
    maintain_chronology(&fx.main_db, &git, fx.main_repo);
    assert_eq!(w.origin_refs(), before);
    assert_eq!(forget(), 0, "the history was read again");

    write(
        &fx.helper_dir,
        "docs/done.md",
        &done_md(&["T-000900", "T-500001"]),
    );
    w.sync_helper();
    assert_ne!(w.origin_refs(), before);
    assert!(ran(), "the teammate's push");
    let done = fs::read_to_string(fx.main_dir.join("docs/done.md")).unwrap();
    assert!(done.contains("T-500001"), "{done}");
}

/// An independent start of the chronology writes no journals for the files only
/// the owner publishes. The next edit of a rule still has to reach the others.
#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn a_rule_without_a_journal_still_reaches_the_participant() {
    use crate::git_sync::{commit_files_onto_rev, FileChange};
    use crate::sync::autocommit::{SDH_COMMIT_EMAIL, SDH_COMMIT_NAME};
    use crate::sync::edit_clocks::compact_ledger_path;

    const RULE: &str = "docs/sdh_skills/sdh-debugging.md";
    let w = World::new();
    w.join();
    w.sync_owner();
    let fx = &w.fx;
    let journal = compact_ledger_path(RULE).unwrap();
    for branch in ["dev", "helper-dev"] {
        assert!(fx.remote_file(branch, &journal).is_some(), "{branch}");
        let tip = fx.remote_rev(branch).unwrap();
        g(&fx.main_dir, &["fetch", "-q", "origin"]);
        let change = FileChange {
            rel_path: journal.clone().into(),
            content: None,
        };
        let next = commit_files_onto_rev(
            &gb(),
            &fx.main_dir,
            &tip,
            &[change],
            "chore(sdh-sync): sync shared files\n\nSDH-Participant: owner",
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )
        .unwrap()
        .unwrap();
        let refspec = format!("{next}:refs/heads/{branch}");
        g(&fx.main_dir, &["push", "-q", "origin", &refspec]);
    }
    g(&fx.main_dir, &["pull", "-q", "--ff-only", "origin", "dev"]);
    w.sync_helper();

    let text = "# The owner's new debugging rule\n";
    fx.main_db
        .upsert_template_file("_global", "skill.sdh-debugging.md.tmpl", text, true)
        .unwrap();
    for _ in 0..3 {
        let pass = w.sync_owner();
        let held = |issue: &crate::models::SyncIssue| {
            let detail = issue.detail.as_deref().unwrap_or_default();
            detail.contains("missing edit clocks")
        };
        assert!(!pass.errors.iter().any(held), "{:?}", pass.errors);
    }
    for branch in ["dev", "helper-dev"] {
        assert_eq!(fx.remote_file(branch, RULE).as_deref(), Some(text));
    }
    w.sync_helper();
    assert_eq!(w.helper_file(RULE), text);
}

/// T-000354: a participant whose checkout already has the owner's next rule
/// delivers to dev. The rule is not theirs to publish, and its journal without
/// it would describe content dev does not have.
#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn a_rule_journal_travels_only_with_the_rule() {
    use crate::sync::edit_clocks::{
        compact_ledger_path, value_hash, ClockEntry, ClockLedger, FILE_KEY,
    };

    const RULE: &str = "docs/sdh_skills/sdh-debugging.md";
    let w = World::new();
    w.join();
    let fx = &w.fx;
    let root = &fx.helper_dir;
    let journal = compact_ledger_path(RULE).unwrap();
    let text = "# The owner's new debugging rule\n";
    let mut ledger = ClockLedger::parse_at(w.helper_file(&journal).as_bytes(), &journal).unwrap();
    ledger.stamp(
        FILE_KEY,
        ClockEntry {
            h: value_hash(text.as_bytes()),
            t: chrono::Utc::now().timestamp() + 60,
            src: "w:owner".into(),
            del: false,
        },
    );
    write(root, RULE, text);
    write(root, &journal, &ledger.serialize().unwrap());
    write(
        root,
        ".sdh/app-versions/helper.json",
        "{\"app_version\":\"9.9.9\"}\n",
    );
    g(root, &["fetch", "-q", "origin"]);
    let dev = g(root, &["rev-parse", "origin/dev"]);
    for (role, login, publishes) in [
        (ss::Role::Contributor, "helper", false),
        (ss::Role::Main, "Owner", true),
    ] {
        let mut diags = Vec::new();
        let sent = worktree_commit_on_tip(
            &gb(),
            root,
            &dev,
            &plumb_pathspec(role, login, true),
            login,
            &[],
            &Some(Default::default()),
            &Default::default(),
            false,
            &mut diags,
        )
        .unwrap()
        .expect("something to deliver");
        assert!(diags.is_empty(), "{diags:?}");
        let changed = g(root, &["diff", "--name-only", &dev, &sent]);
        let has = |path: &str| changed.lines().any(|line| line == path);
        assert_eq!(
            (has(RULE), has(&journal)),
            (publishes, publishes),
            "{login}: {changed}"
        );
    }
}

/// An older SDH published a note without its journal. Every branch holds the same
/// bytes, so one such file must not stop the chronology of the repository.
#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn an_agreed_note_without_a_journal_does_not_stop_the_repository() {
    use crate::git_sync::{commit_files_onto_rev, FileChange, FileContent};
    use crate::sync::autocommit::{SDH_COMMIT_EMAIL, SDH_COMMIT_NAME};
    use crate::sync::edit_clocks::compact_ledger_path;

    const NOTE: &str = "docs/InOutBox/outbox/peer/NOTE-001_unclocked.md";
    let w = World::new();
    w.join();
    w.sync_owner();
    let fx = &w.fx;
    let journal = compact_ledger_path(NOTE).unwrap();
    let text = "# Published without a journal\n";
    g(&fx.main_dir, &["fetch", "-q", "origin"]);
    for branch in ["dev", "helper-dev"] {
        let change = FileChange {
            rel_path: NOTE.into(),
            content: Some(FileContent::Bytes(text.into())),
        };
        let next = commit_files_onto_rev(
            &gb(),
            &fx.main_dir,
            &fx.remote_rev(branch).unwrap(),
            &[change],
            "chore(sdh-sync): sync shared files\n\nSDH-Participant: owner",
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )
        .unwrap()
        .unwrap();
        let refspec = format!("{next}:refs/heads/{branch}");
        g(&fx.main_dir, &["push", "-q", "origin", &refspec]);
    }
    for _ in 0..3 {
        maintain_chronology(&fx.main_db, &gb(), fx.main_repo);
    }
    let status = maintenance_status(&fx.main_db, fx.main_repo);
    assert_eq!(status.state, "verified", "{status:?}");
    for branch in ["dev", "helper-dev"] {
        assert_eq!(fx.remote_file(branch, NOTE).as_deref(), Some(text));
        assert!(fx.remote_file(branch, &journal).is_some(), "{branch}");
    }

    // The next edit is an ordinary one and reaches the other side.
    let edited = "# Edited by its author\n";
    write(&fx.main_dir, NOTE, edited);
    w.sync_owner();
    w.sync_helper();
    assert_eq!(w.helper_file(NOTE), edited);
}

/// The owner works on the participant's branch, and their own local `dev` stays
/// behind from before the format changed. A pass delivered that old marker, with
/// its journals, over the published one.
#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn a_stale_local_dev_never_rolls_back_the_published_chronology() {
    use crate::sync::edit_clocks::{
        parse_protocol, CHRONOLOGY_VERSION, CLOCKS_DIR, COMPACT_CHRONOLOGY_VERSION, PROTOCOL_PATH,
    };

    let w = World::new();
    w.join();
    let fx = &w.fx;
    let owner = &fx.main_dir;
    let version = |marker: &str| parse_protocol(marker.as_bytes()).unwrap().chronology;
    let published = || {
        ["dev", "helper-dev"].map(|branch| {
            let marker = fx.remote_file(branch, PROTOCOL_PATH).unwrap();
            let journals = format!("{CLOCKS_DIR}/");
            let journals = g(&fx.origin, &["ls-tree", "--name-only", branch, &journals]);
            (version(&marker), journals)
        })
    };
    w.sync_owner();
    let before = published();
    assert_eq!(before[1].0, COMPACT_CHRONOLOGY_VERSION, "{before:?}");

    let old = g(owner, &["log", "--format=%H", "dev", "--", PROTOCOL_PATH])
        .lines()
        .find(|rev| {
            let marker = g(owner, &["show", &format!("{rev}:{PROTOCOL_PATH}")]);
            version(&marker) == CHRONOLOGY_VERSION
        })
        .map(str::to_owned)
        .expect("the first activation is in the history");
    g(owner, &["checkout", "-q", "-B", "dev", &old]);
    write(owner, "private.rs", "unfinished\n");
    g(owner, &["add", "private.rs"]);
    g(owner, &["commit", "-qm", "unfinished local work"]);
    let stale = g(owner, &["rev-parse", "dev"]);
    g(owner, &["checkout", "-q", "helper-dev"]);

    for _ in 0..2 {
        w.sync_owner();
        assert_eq!(published(), before);
    }
    assert_eq!(g(owner, &["rev-parse", "dev"]), stale);
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn parked_todo_transport_does_not_undo_a_newer_release_slot() {
    check_parked_todo_transport(false);
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn parked_todo_transport_keeps_dirty_index_and_private_history_local() {
    check_parked_todo_transport(true);
}

struct World {
    fx: TwoInstalls,
    auto_activate: bool,
    owner_home: TempDir,
    helper_home: TempDir,
    /// A project of the helper that has nothing to do with the shared repo:
    /// the helper's first sync (before the join) runs on it.
    scratch: i64,
    master0: String,
    hook_log: PathBuf,
    /// Refs of the remote at the last check.
    refs: RefCell<BTreeMap<String, String>>,
}

impl World {
    fn new() -> World {
        let fx = two_installs();
        crate::template_seeder::seed_bundled_templates(&fx.main_db).unwrap();
        crate::template_seeder::seed_bundled_templates(&fx.helper_db).unwrap();
        let scratch = fx
            .helper_db
            .create_project("Scratch", None, "standard")
            .unwrap()
            .id;
        // The owner's repo carries a user-section `.gitignore` that hides the
        // task files (the global rules say it should).
        write(&fx.main_dir, ".gitignore", "docs/todo.md\ndocs/done.md\n");
        g(&fx.main_dir, &["add", ".gitignore"]);
        g(&fx.main_dir, &["commit", "-q", "-m", "gitignore"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
        g(&fx.helper_dir, &["fetch", "-q", "origin"]);

        let hook_log = fx._tmp.path().join("violations.log");
        let hook = fx.origin.join("hooks").join("update");
        let script = format!(
            "#!/bin/sh\n\
             LOG=\"{log}\"\n\
             ref=\"$1\"; old=\"$2\"; new=\"$3\"\n\
             case \"$ref\" in\n\
               refs/heads/master|refs/heads/main) echo \"$ref $old $new: master/main written\" >> \"$LOG\"; exit 1;;\n\
             esac\n\
             if [ \"$new\" = \"{zero}\" ]; then echo \"$ref deleted\" >> \"$LOG\"; exit 1; fi\n\
             if [ \"$old\" != \"{zero}\" ] && ! git merge-base --is-ancestor \"$old\" \"$new\"; then\n\
               echo \"$ref $old $new: not a fast-forward\" >> \"$LOG\"; exit 1\n\
             fi\n\
             exit 0\n",
            log = hook_log.to_string_lossy().replace('\\', "/"),
            zero = ZERO
        );
        fs::write(&hook, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let master0 = fx.remote_rev("master").unwrap();
        let w = World {
            fx,
            auto_activate: true,
            owner_home: TempDir::new().unwrap(),
            helper_home: TempDir::new().unwrap(),
            scratch,
            master0,
            hook_log,
            refs: RefCell::new(BTreeMap::new()),
        };
        *w.refs.borrow_mut() = w.origin_refs();
        w
    }

    // ----- the user's actions ------------------------------------------------------

    /// The owner presses sync on the project.
    fn sync_owner(&self) -> SyncResult {
        let r = run_project_sync_with_activation(
            &self.fx.main_db,
            self.fx.project_id,
            Some(self.owner_home.path().to_path_buf()),
            self.auto_activate,
        )
        .unwrap();
        arm_driver(&self.fx.main_dir);
        self.log("owner", &r);
        self.check_origin();
        r
    }

    /// The helper presses sync on the project the repo is in (before the join
    /// has put the repo in one: on an unrelated project of theirs).
    fn sync_helper(&self) -> SyncResult {
        let project = self
            .fx
            .helper_db
            .get_repository(self.fx.helper_repo)
            .unwrap()
            .project_id
            .unwrap_or(self.scratch);
        let r = run_project_sync_with_activation(
            &self.fx.helper_db,
            project,
            Some(self.helper_home.path().to_path_buf()),
            self.auto_activate,
        )
        .unwrap();
        arm_driver(&self.fx.helper_dir);
        self.log("helper", &r);
        self.check_origin();
        r
    }

    /// The user opens the repo in the UI: the bug mirror is migrated and the
    /// task mirror is built from the files.
    fn open(db: &AppDb, repo: i64) {
        crate::sync::bugs::migrate_bugs_for_repo(db, repo).unwrap();
        crate::sync::tasks::sync_tasks_for_repo(db, repo).unwrap();
    }

    fn open_owner(&self) {
        Self::open(&self.fx.main_db, self.fx.main_repo);
    }

    fn open_helper(&self) {
        Self::open(&self.fx.helper_db, self.fx.helper_repo);
    }

    /// The "+ Add bug" button: the body of `create_bug`.
    fn add_bug(db: &AppDb, repo: i64, description: &str) -> String {
        let _ = crate::sync::reconcile_bugs_for_repo(db, repo);
        let nid = ss::allocate_bug_numeric_id(db, repo).unwrap();
        let now = crate::db::utc_now_rfc3339();
        let bug = db
            .insert_bug(
                repo,
                nid,
                &now,
                description,
                "major",
                "logic",
                "created",
                0,
                None,
                None,
            )
            .unwrap();
        db.insert_bug_event(bug.id, "created", None, Some("created"), &bug.created_at)
            .unwrap();
        crate::sync::regenerate_bugs_md(db, repo).unwrap();
        bug.display_id
    }

    /// The owner switches shared mode on with the file tracking the dialog
    /// asks for: enable (removing the blocking lines), a done.md that exists,
    /// one sync. Leaves the owner on `dev` with everything pushed.
    fn owner_shares(&self) {
        enable_shared_mode(&self.fx.main_db, &gb(), self.fx.main_repo, true).unwrap();
        write(&self.fx.main_dir, "docs/done.md", &done_md(&["T-000900"]));
        self.sync_owner();
    }

    fn request_join(&self) {
        if !self.auto_activate {
            self.sync_helper();
            return;
        }
        // The repository card's explicit Sync files the request; an
        // unrelated project sync may discover the repo but cannot file it.
        let _writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
        let result = crate::sync::project_sync::probe_shared_repos_scope(
            &self.fx.helper_db,
            Some(self.helper_home.path().to_path_buf()),
            Some(self.fx.helper_repo),
        )
        .unwrap();
        arm_driver(&self.fx.helper_dir);
        self.log("helper requested join", &result);
        self.check_origin();
    }

    fn approve_helper(&self) -> ss::ApproveJoinResult {
        let fx = &self.fx;
        let git = gb();
        if !self.auto_activate {
            return approve_join_request(&fx.main_db, Some(&git), fx.main_repo, "helper").unwrap();
        }
        let owner = || maintain_chronology(&fx.main_db, &git, fx.main_repo);
        owner();
        let approval = fixture_queue_chronology_approval(
            &fx.main_db,
            Some(&git),
            &fx.main_db.get_repository(fx.main_repo).unwrap(),
            &fx.main_dir,
            "owner",
            "helper",
            Some("helper-dev"),
        )
        .unwrap();
        // Maintenance publishes the approval and creates the helper's ref
        // atomically, then observes the enrollment on its following pass.
        owner();
        owner();
        assert!(
            ss::read_shared_import(&fx.main_db, fx.main_repo)
                .chronology_approvals
                .is_empty(),
            "{:?}",
            maintenance_status(&fx.main_db, fx.main_repo)
        );
        // Each installation's worker observes the new roster, publishes its
        // writer version and adopts the verified ref into its own checkout.
        maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
        owner();
        maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
        approval
    }

    /// The helper joined and the owner approved, through real syncs of both.
    fn join(&self) {
        self.owner_shares();
        self.join_shared();
    }

    fn join_shared(&self) {
        self.request_join();
        self.sync_owner(); // the request arrives
        self.approve_helper();
        self.sync_owner(); // approval committed and pushed, helper-dev plumbed
        self.sync_helper(); // contributor now, publishes its own branch
        self.sync_owner(); // the structure is plumbed into the helper's branch
        self.sync_helper(); // and fast-forwarded onto
    }

    /// Joined, both installs have the repo open and have seen each other's
    /// files (so every later change is an import, not a baseline).
    fn participants(&self) {
        self.join();
        self.open_owner();
        self.open_helper();
        // Opening the repo regenerated the bug file in both work trees while the
        // other side's commits were on their way: the repo may ask for the Merge
        // button, as a user would press it.
        self.settle();
    }

    // ----- observation -----------------------------------------------------------------

    fn origin_refs(&self) -> BTreeMap<String, String> {
        g(
            &self.fx.origin,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(r, o)| (r.to_string(), o.to_string()))
        .collect()
    }

    /// The remote's own record is empty, master is where it was, no `main`
    /// branch appeared and every ref moved forward only.
    fn check_origin(&self) {
        let log = fs::read_to_string(&self.hook_log).unwrap_or_default();
        assert!(
            log.trim().is_empty(),
            "the remote refused updates:\n{}",
            log
        );
        let now = self.origin_refs();
        assert_eq!(
            now.get("refs/heads/master").map(String::as_str),
            Some(self.master0.as_str()),
            "master moved"
        );
        assert!(
            !now.contains_key("refs/heads/main"),
            "a main branch appeared"
        );
        for (r, old) in self.refs.borrow().iter() {
            let new = now.get(r).unwrap_or_else(|| panic!("{} was deleted", r));
            let ok = Command::new("git")
                .args(["merge-base", "--is-ancestor", old, new])
                .current_dir(&self.fx.origin)
                .status()
                .unwrap()
                .success();
            assert!(ok, "{} did not fast-forward: {} -> {}", r, old, new);
        }
        *self.refs.borrow_mut() = now;
    }

    /// Shown only when a test fails (captured output): what each sync said.
    fn log(&self, who: &str, r: &SyncResult) {
        let issues: Vec<String> = r
            .errors
            .iter()
            .map(|i| {
                format!(
                    "{:?}[{}]{}",
                    i.code,
                    i.target.as_deref().unwrap_or(""),
                    i.detail
                        .as_deref()
                        .map(|d| format!(": {}", d.replace('\n', " / ").replace('\t', "")))
                        .unwrap_or_default()
                )
            })
            .collect();
        eprintln!(
            "sync {:6} committed={:?} owner_status={:?} helper_status={:?} issues={:?}",
            who,
            r.committed,
            self.fx.main_status(),
            self.fx.helper_status(),
            issues
        );
        for (name, dir, status) in [
            ("owner", &self.fx.main_dir, self.fx.main_status()),
            ("helper", &self.fx.helper_dir, self.fx.helper_status()),
        ] {
            if status.is_some() {
                eprintln!(
                    "  {} tree: [{}] graph: [{}]",
                    name,
                    g(dir, &["status", "--porcelain"]).replace('\n', "; "),
                    g(dir, &["log", "--graph", "--oneline", "--all", "-12"]).replace('\n', " | ")
                );
            }
        }
    }

    fn owner_file(&self, rel: &str) -> String {
        fs::read_to_string(self.fx.main_dir.join(rel)).unwrap_or_default()
    }

    fn helper_file(&self, rel: &str) -> String {
        fs::read_to_string(self.fx.helper_dir.join(rel)).unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn done_md(ids: &[&str]) -> String {
    let mut s = String::from("## 2026-10-20\n\n");
    for id in ids {
        s.push_str(&format!("- {} | task {} | v1.0.0\n", id, id));
    }
    s
}

fn task_line(id: &str, description: &str, status: &str) -> String {
    format!(
        "- [ ] {} | {} | 1 | low | {} | 2026-10-01\n",
        id, description, status
    )
}

fn append(dir: &Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    let mut cur = fs::read_to_string(&p).unwrap_or_default();
    if !cur.is_empty() && !cur.ends_with('\n') {
        cur.push('\n');
    }
    cur.push_str(text);
    fs::write(p, cur).unwrap();
}

/// Rewrite the one line of `rel` whose id is `id`.
fn edit_line(dir: &Path, rel: &str, id: &str, f: impl Fn(&str) -> String) {
    let p = dir.join(rel);
    let text = fs::read_to_string(&p).unwrap();
    let mut found = false;
    let out: Vec<String> = text
        .lines()
        .map(|l| {
            if l.contains(id) && !found {
                found = true;
                f(l)
            } else {
                l.to_string()
            }
        })
        .collect();
    assert!(found, "{} has no line for {}:\n{}", rel, id, text);
    fs::write(p, out.join("\n") + "\n").unwrap();
}

/// The `|`-separated field `n` (0 = id) of the todo line of `id`.
fn todo_field(text: &str, id: &str, n: usize) -> Option<String> {
    let line = text.lines().find(|l| l.contains(id))?;
    let line = line
        .trim_start_matches("- [ ] ")
        .trim_start_matches("- [x] ");
    line.split('|').nth(n).map(|s| s.trim().to_string())
}

fn status_in(text: &str, id: &str) -> Option<String> {
    todo_field(text, id, 4)
}

fn no_markers(text: &str) {
    for m in ["<<<<<<<", "=======", ">>>>>>>"] {
        assert!(!text.contains(m), "conflict marker {} in:\n{}", m, text);
    }
}

fn events(db: &AppDb) -> Vec<ActivityEvent> {
    db.read_timeline_filtered(
        &TimelineFilter {
            start_date: "1970-01-01".into(),
            end_date: "2100-01-01".into(),
            event_kinds: None,
            project_ids: None,
            repo_ids: None,
            search: None,
            author: None,
            author_is_me: false,
        },
        0,
        1000,
    )
    .unwrap()
}

fn task_db_status(db: &AppDb, repo: i64, id: &str) -> Option<String> {
    db.list_tasks_by_repo(repo, "todo")
        .unwrap()
        .into_iter()
        .find(|t| t.task_id == id)
        .and_then(|t| t.status)
}

fn task_db_description(db: &AppDb, repo: i64, id: &str) -> Option<String> {
    db.list_tasks_by_repo(repo, "todo")
        .unwrap()
        .into_iter()
        .find(|t| t.task_id == id)
        .map(|t| t.description)
}

fn shared_role(db: &AppDb, repo: i64) -> Option<String> {
    db.get_shared_state(repo).unwrap().shared_role
}

fn tracked(dir: &Path, rev: &str) -> Vec<String> {
    g(dir, &["ls-tree", "-r", "--name-only", rev])
        .lines()
        .map(String::from)
        .collect()
}

// ---------------------------------------------------------------------------
// Verification 1
// ---------------------------------------------------------------------------

/// Verification 1: the owner switches shared mode on. The preflight reports the
/// `.gitignore` line that hides the task files, enable refuses until the line
/// is removed, and after one sync origin/dev carries `.sdh/project.json`, the
/// `merge=sdh` attributes and the tracked task files; the driver is registered
/// in `.git/config`.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn v1_owner_enables_shared_mode_and_the_sync_publishes_the_structure() {
    let w = World::new();
    let fx = &w.fx;

    let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(!pre.missing_project && !pre.missing_dev_branch);
    let lines: Vec<&str> = pre.blocking_lines.iter().map(|l| l.text.as_str()).collect();
    assert!(lines.contains(&"docs/todo.md"), "{:?}", pre.blocking_lines);
    // Without the removal the dialog's answer is a refusal and nothing flipped.
    assert!(enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).is_err());
    assert!(
        !fx.main_db
            .get_shared_state(fx.main_repo)
            .unwrap()
            .shared_mode
    );
    assert!(w.owner_file(".gitignore").contains("docs/todo.md"));

    enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, true).unwrap();
    let ignore = w.owner_file(".gitignore");
    assert!(
        !ignore.lines().any(|l| l.trim() == "docs/todo.md"),
        "the blocking line is gone: {}",
        ignore
    );
    write(&fx.main_dir, "docs/done.md", &done_md(&["T-000900"]));
    let res = w.sync_owner();
    assert!(
        res.committed.contains(&"api".to_string()),
        "{:?} {:?}",
        res.committed,
        res.errors
    );

    let structure = fx.remote_file("dev", ".sdh/project.json").unwrap();
    assert!(structure.contains("\"Owner\""), "{}", structure);
    let attrs = fx.remote_file("dev", ".gitattributes").unwrap();
    for rule in [
        "docs/todo.md merge=sdh",
        "docs/done.md merge=sdh",
        "docs/bug-reports.md merge=sdh",
    ] {
        assert!(attrs.lines().any(|l| l == rule), "{}\n{}", rule, attrs);
    }
    let files = tracked(&fx.main_dir, "origin/dev");
    for f in ["docs/todo.md", "docs/done.md", "docs/bug-reports.md"] {
        assert!(
            files.iter().any(|x| x == f),
            "{} not tracked: {:?}",
            f,
            files
        );
    }
    // Not ignored any more, and the driver is registered.
    assert!(!Command::new("git")
        .args(["check-ignore", "-q", "docs/todo.md"])
        .current_dir(&fx.main_dir)
        .status()
        .unwrap()
        .success());
    assert!(g(&fx.main_dir, &["config", "--local", "merge.sdh.driver"]).contains("--merge-driver"));
    // Local and remote dev agree at activation. The settled recovered
    // chronology must then leave the branch unchanged on another sync.
    assert_eq!(
        g(&fx.main_dir, &["rev-parse", "dev"]),
        fx.remote_rev("dev").unwrap()
    );
    let recovered = settle_fixture_history_recovery(&w);
    let again = w.sync_owner();
    assert!(again.committed.is_empty(), "{:?}", again.committed);
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(recovered.as_str()));
    assert_eq!(w.fx.main_status(), None);
    w.check_origin();
}

// ---------------------------------------------------------------------------
// Verification 2
// ---------------------------------------------------------------------------

/// Verification 2: the helper clones, picks their own branch and syncs; the
/// owner's next sync shows the request; the owner approves; after both sync the
/// helper is a contributor with the band 500000, and the helper's project was
/// created locally with the role of the repo read from the structure.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn v2_helper_joins_the_owner_approves_and_the_helper_becomes_a_contributor() {
    let w = World::new();
    let fx = &w.fx;
    w.owner_shares();

    fx.helper_db
        .set_autocommit_branch(fx.helper_repo, Some("helper-dev"))
        .unwrap();
    let before = fx.helper_db.get_repository(fx.helper_repo).unwrap();
    assert!(
        before.project_id.is_none(),
        "the repo starts outside any project"
    );
    w.request_join();
    assert_eq!(fx.helper_status().as_deref(), Some("pending_approval"));
    assert_eq!(
        shared_role(&fx.helper_db, fx.helper_repo).as_deref(),
        Some("pending")
    );
    // The helper's project was created from the structure, with the role in it.
    let repo = fx.helper_db.get_repository(fx.helper_repo).unwrap();
    assert_eq!(repo.role.as_deref(), Some("server"));
    let project = fx.helper_db.get_project(repo.project_id.unwrap()).unwrap();
    assert_eq!(project.name, "Acme");
    assert!(fx
        .remote_file("dev", ".sdh/requests/helper.json")
        .unwrap()
        .contains("helper-dev"));

    // The owner's sync brings the request in front of them.
    w.sync_owner();
    let reqs = list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo).unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].login, "helper");
    assert_eq!(reqs[0].branch, "helper-dev");

    let approved = w.approve_helper();
    assert_eq!(approved.structure.participants.len(), 1);
    w.sync_owner(); // approval committed and pushed
    w.sync_helper(); // contributor now, publishes its own branch
    w.sync_owner(); // the structure is plumbed into the helper's branch
    w.sync_helper(); // and the helper's checkout fast-forwards onto it

    assert_eq!(
        shared_role(&fx.helper_db, fx.helper_repo).as_deref(),
        Some("contributor")
    );
    assert_eq!(fx.helper_status(), None);
    let s = get_repo_structure(&fx.helper_db, Some(&gb()), fx.helper_repo)
        .unwrap()
        .unwrap();
    assert_eq!(s.participants.len(), 1);
    assert_eq!(s.participants[0].login, "helper");
    assert_eq!(s.participants[0].band_start, 500_000);
    // The owner's side: the request is settled, the participant is recorded.
    assert!(list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo)
        .unwrap()
        .is_empty());
    assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
    // The helper's checkout got the shared files; the project stays the same one.
    assert!(w.helper_file(".sdh/project.json").contains("\"Owner\""));
    assert!(fx.helper_dir.join("docs/todo.md").exists());
    let repo = fx.helper_db.get_repository(fx.helper_repo).unwrap();
    assert_eq!(repo.project_id, Some(project.id));
    assert_eq!(repo.role.as_deref(), Some("server"));
    w.check_origin();
}

/// Verification 2, stale checkout: the helper's own branch is created from
/// `origin/dev` AFTER the owner shared, so the helper's work tree holds the
/// structure without participants. After the owner approves, that stale copy
/// must not beat the owner's newer one on origin/dev: the helper becomes a
/// contributor and the request does not come back to origin/dev.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn v2_a_stale_worktree_structure_does_not_keep_the_helper_pending() {
    let w = World::new();
    let fx = &w.fx;
    w.owner_shares();
    g(&fx.helper_dir, &["fetch", "-q", "origin"]);
    g(
        &fx.helper_dir,
        &["checkout", "-q", "-B", "helper-dev", "origin/dev"],
    );
    assert!(
        w.helper_file(".sdh/project.json")
            .contains("\"participants\": []"),
        "the checkout holds the structure without participants"
    );
    fx.helper_db
        .set_autocommit_branch(fx.helper_repo, Some("helper-dev"))
        .unwrap();

    w.request_join();
    assert_eq!(
        shared_role(&fx.helper_db, fx.helper_repo).as_deref(),
        Some("pending")
    );
    w.sync_owner();
    w.approve_helper();
    w.sync_owner(); // approval committed and pushed
    w.sync_helper();
    assert_eq!(
        shared_role(&fx.helper_db, fx.helper_repo).as_deref(),
        Some("contributor"),
        "the owner's newer structure on origin/dev wins over the stale copy"
    );
    w.sync_owner();
    w.sync_helper();
    assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
    assert_eq!(
        shared_role(&fx.helper_db, fx.helper_repo).as_deref(),
        Some("contributor")
    );
    w.check_origin();
}

/// A contributor with no project at all has nothing to run a project sync on:
/// the sidebar "Sync" probe must start the join by itself -- the project is
/// created from the structure, the repo is assigned with its role, the role is
/// pending and the request is on the owner's dev branch.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn the_probe_alone_starts_the_join_of_a_helper_without_a_project() {
    let w = World::new();
    let fx = &w.fx;
    w.owner_shares();
    fx.helper_db
        .set_autocommit_branch(fx.helper_repo, Some("helper-dev"))
        .unwrap();
    let before = fx.helper_db.get_repository(fx.helper_repo).unwrap();
    assert!(before.project_id.is_none(), "the repo is in no project");

    let r = crate::sync::project_sync::probe_shared_repos_in(
        &fx.helper_db,
        Some(w.helper_home.path().to_path_buf()),
    )
    .unwrap();
    // The only remark is the pending-approval notice, once.
    assert_eq!(r.errors.len(), 1, "{:?}", r.errors);
    assert_eq!(
        r.errors[0].code,
        crate::models::SyncIssueCode::SharedPendingApproval
    );

    let repo = fx.helper_db.get_repository(fx.helper_repo).unwrap();
    let project = fx.helper_db.get_project(repo.project_id.unwrap()).unwrap();
    assert_eq!(project.name, "Acme");
    assert_eq!(repo.role.as_deref(), Some("server"));
    assert_eq!(
        shared_role(&fx.helper_db, fx.helper_repo).as_deref(),
        Some("pending")
    );
    assert!(fx
        .remote_file("dev", ".sdh/requests/helper.json")
        .unwrap()
        .contains("helper-dev"));
    w.check_origin();
}

// ---------------------------------------------------------------------------
// Scenario helpers
// ---------------------------------------------------------------------------

impl World {
    /// The two users keep pressing sync, and "Merge" whenever a repo asks for
    /// it (the `needs_manual_merge` status), until a whole round changes
    /// nothing. Returns who had to press the button.
    fn settle(&self) -> Vec<&'static str> {
        let mut pressed = Vec::new();
        for _ in 0..6 {
            let mut moved = false;
            moved |= !self.sync_helper().committed.is_empty();
            if self.fx.helper_status().as_deref() == Some("needs_manual_merge") {
                let r =
                    merge_shared_upstream(&self.fx.helper_db, &gb(), self.fx.helper_repo).unwrap();
                assert_eq!(r.outcome, "merged", "helper: {:?}", r);
                pressed.push("helper");
                moved = true;
            }
            moved |= !self.sync_owner().committed.is_empty();
            if self.fx.main_status().as_deref() == Some("needs_manual_merge") {
                let r = merge_shared_upstream(&self.fx.main_db, &gb(), self.fx.main_repo).unwrap();
                assert_eq!(r.outcome, "merged", "owner: {:?}", r);
                pressed.push("owner");
                moved = true;
            }
            if !moved && self.fx.helper_status().is_none() && self.fx.main_status().is_none() {
                return pressed;
            }
        }
        panic!(
            "the two installs did not settle: helper {:?}, owner {:?}",
            self.fx.helper_status(),
            self.fx.main_status()
        );
    }

    /// Both users have the same three open tasks, T-000001 (the skeleton's) to
    /// T-000003, in their `todo.md`, mirrored in both databases.
    fn shared_tasks(&self) {
        self.participants();
        append(
            &self.fx.main_dir,
            "docs/todo.md",
            &(task_line("T-000002", "second task", "open")
                + &task_line("T-000003", "third task", "open")),
        );
        if self.fx.remote_file("dev", ".sdh/protocol.json").is_some() {
            // Opening the tab reads the committed, verified snapshot while
            // the two new rows are still local edits awaiting publication.
            let report =
                crate::sync::tasks::sync_tasks_for_repo(&self.fx.main_db, self.fx.main_repo)
                    .unwrap();
            assert_eq!(report.imported, 0);
            for id in ["T-000002", "T-000003"] {
                assert!(task_db_description(&self.fx.main_db, self.fx.main_repo, id).is_none());
            }
        } else {
            self.open_owner();
        }
        self.sync_owner();
        self.sync_helper();
        self.open_helper();
        for text in [
            self.owner_file("docs/todo.md"),
            self.helper_file("docs/todo.md"),
        ] {
            assert!(
                text.contains("T-000002") && text.contains("T-000003"),
                "{}",
                text
            );
        }
    }

    /// The helper's work of item 3: a task by hand and a bug by the button,
    /// synced; the owner synced once to receive it.
    fn helper_work(&self) -> String {
        append(
            &self.fx.helper_dir,
            "docs/todo.md",
            &task_line("T-500000", "helper task", "open"),
        );
        let bug = World::add_bug(&self.fx.helper_db, self.fx.helper_repo, "helper bug");
        self.sync_helper();
        self.sync_owner();
        bug
    }
}

// ---------------------------------------------------------------------------
// Verification 3
// ---------------------------------------------------------------------------

/// Verification 3: the helper creates the task `T-500000` and a bug with the
/// button (`B-500000`); after the helper's sync and the owner's, the owner has
/// both, with the helper as the author in the timeline, and the owner's next
/// bug from the button is the owner's next number, not `B-500001`.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn v3_helpers_task_and_bug_reach_the_owner_with_their_author_and_the_bands_hold() {
    let w = World::new();
    let fx = &w.fx;
    w.participants();
    let own = World::add_bug(&fx.main_db, fx.main_repo, "owner bug");
    // The template's example row sits in an HTML comment and is not a bug.
    assert_eq!(own, "B-000001");
    let own_n: i64 = own[2..].parse().unwrap();
    w.sync_owner();
    w.sync_helper();

    let bug = w.helper_work();
    assert_eq!(bug, "B-500000", "the helper's band");

    // The owner's database has the task and the bug.
    assert_eq!(
        task_db_description(&fx.main_db, fx.main_repo, "T-500000").as_deref(),
        Some("helper task")
    );
    let got = fx
        .main_db
        .get_bug_by_display_id(fx.main_repo, "B-500000")
        .unwrap()
        .expect("the helper's bug is in the owner's database");
    assert_eq!(got.description, "helper bug");
    assert_eq!(got.numeric_id, 500_000);
    // ... and in the files the owner's tabs are rendered from.
    assert!(w.owner_file("docs/todo.md").contains("T-500000"));
    assert!(w.owner_file("docs/bug-reports.md").contains("B-500000"));
    // Opening the tab does not duplicate or lose the task.
    w.open_owner();
    let rows = fx.main_db.list_tasks_by_repo(fx.main_repo, "todo").unwrap();
    assert_eq!(rows.iter().filter(|t| t.task_id == "T-500000").count(), 1);

    // The timeline names the helper as the author of both.
    let evs = events(&fx.main_db);
    let task_ev: Vec<_> = evs
        .iter()
        .filter(|e| e.kind == "task_event" && e.task_display_id.as_deref() == Some("T-500000"))
        .collect();
    let bug_ev: Vec<_> = evs
        .iter()
        .filter(|e| e.kind == "bug_event" && e.bug_display_id.as_deref() == Some("B-500000"))
        .collect();
    assert!(!task_ev.is_empty() && !bug_ev.is_empty(), "{:?}", evs);
    for e in task_ev.iter().chain(bug_ev.iter()) {
        assert_eq!(e.author.as_deref(), Some("helper"), "{:?}", e);
    }
    // The owner's own bug is theirs (no author).
    assert!(evs
        .iter()
        .filter(|e| e.bug_display_id.as_deref() == Some(own.as_str()))
        .all(|e| e.author.is_none()));

    // The owner's next bug stays below the helper's band.
    assert_eq!(
        ss::allocate_bug_numeric_id(&fx.main_db, fx.main_repo).unwrap(),
        own_n + 1
    );
    assert_eq!(
        World::add_bug(&fx.main_db, fx.main_repo, "owner bug 2"),
        format!("B-{:06}", own_n + 1)
    );
    w.check_origin();
}

// ---------------------------------------------------------------------------
// Verification 4
// ---------------------------------------------------------------------------

/// Verification 4: the owner and the helper change different tasks of the same
/// `todo.md` between two syncs. After the syncs (and the Merge button wherever
/// a repo asks for it) both work trees and both branches on the remote hold
/// both edits, and no conflict marker is anywhere.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn v4_different_tasks_of_one_todo_are_both_kept_everywhere() {
    let w = World::new();
    let fx = &w.fx;
    w.shared_tasks();

    edit_line(&fx.main_dir, "docs/todo.md", "T-000002", |l| {
        l.replace("second task", "second task, edited by the owner")
    });
    edit_line(&fx.helper_dir, "docs/todo.md", "T-000003", |l| {
        l.replace("third task", "third task, edited by the helper")
    });
    let pressed = w.settle();
    eprintln!("v4: Merge pressed by {:?}", pressed);

    let places = [
        ("owner work tree", w.owner_file("docs/todo.md")),
        ("helper work tree", w.helper_file("docs/todo.md")),
        ("origin/dev", fx.remote_file("dev", "docs/todo.md").unwrap()),
        (
            "origin/helper-dev",
            fx.remote_file("helper-dev", "docs/todo.md").unwrap(),
        ),
    ];
    for (name, text) in &places {
        no_markers(text);
        assert_eq!(
            todo_field(text, "T-000002", 1).as_deref(),
            Some("second task, edited by the owner"),
            "{}:\n{}",
            name,
            text
        );
        assert_eq!(
            todo_field(text, "T-000003", 1).as_deref(),
            Some("third task, edited by the helper"),
            "{}:\n{}",
            name,
            text
        );
    }
    // The files of the two checkouts are identical, and so are the databases.
    assert_eq!(places[0].1, places[1].1);
    w.open_owner();
    w.open_helper();
    for (db, repo) in [(&fx.main_db, fx.main_repo), (&fx.helper_db, fx.helper_repo)] {
        assert_eq!(
            task_db_description(db, repo, "T-000002").as_deref(),
            Some("second task, edited by the owner")
        );
        assert_eq!(
            task_db_description(db, repo, "T-000003").as_deref(),
            Some("third task, edited by the helper")
        );
    }
    w.check_origin();
}

// ---------------------------------------------------------------------------
// Verification 5
// ---------------------------------------------------------------------------

/// Verification 5: both change the status of the same task between syncs (the
/// owner to `in-progress`, the helper to `review`). Both sides end with the same
/// result: the status that is further along, `review`; and the other way round.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn v5_the_same_task_changed_on_both_sides_ends_with_the_further_status() {
    let mut w = World::new();
    w.auto_activate = false; // The further-status rule is pre-chronology only.
    let fx = &w.fx;
    w.shared_tasks();
    assert!(fx.remote_file("dev", ".sdh/protocol.json").is_none());

    edit_line(&fx.main_dir, "docs/todo.md", "T-000002", |l| {
        l.replace("| open |", "| in-progress |")
    });
    edit_line(&fx.helper_dir, "docs/todo.md", "T-000002", |l| {
        l.replace("| open |", "| review |")
    });
    let pressed = w.settle();
    eprintln!("v5: Merge pressed by {:?}", pressed);

    for (name, text) in [
        ("owner work tree", w.owner_file("docs/todo.md")),
        ("helper work tree", w.helper_file("docs/todo.md")),
        ("origin/dev", fx.remote_file("dev", "docs/todo.md").unwrap()),
        (
            "origin/helper-dev",
            fx.remote_file("helper-dev", "docs/todo.md").unwrap(),
        ),
    ] {
        no_markers(&text);
        assert_eq!(
            status_in(&text, "T-000002").as_deref(),
            Some("review"),
            "{}:\n{}",
            name,
            text
        );
    }
    w.open_owner();
    w.open_helper();
    assert_eq!(
        task_db_status(&fx.main_db, fx.main_repo, "T-000002").as_deref(),
        Some("review")
    );
    assert_eq!(
        task_db_status(&fx.helper_db, fx.helper_repo, "T-000002").as_deref(),
        Some("review")
    );

    // And the other way round: this time the owner is the one further along.
    edit_line(&fx.main_dir, "docs/todo.md", "T-000003", |l| {
        l.replace("| open |", "| review |")
    });
    edit_line(&fx.helper_dir, "docs/todo.md", "T-000003", |l| {
        l.replace("| open |", "| in-progress |")
    });
    w.settle();
    assert_eq!(
        status_in(&w.owner_file("docs/todo.md"), "T-000003").as_deref(),
        Some("review")
    );
    assert_eq!(
        status_in(&w.helper_file("docs/todo.md"), "T-000003").as_deref(),
        Some("review")
    );
    w.check_origin();
}

// ---------------------------------------------------------------------------
// Verification 6
// ---------------------------------------------------------------------------

/// Verification 6: the owner's local AI edits a protected bug description.
/// The next sync holds the uncommitted edit, preserving both worktree and DB.
/// The helper edits the description of `T-500000` in their `todo.md`
/// and syncs: the owner's next sync takes the new description in, in the
/// database and in the file.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn v6_a_protected_local_bug_edit_is_held_and_a_committed_task_edit_is_taken() {
    let w = World::new();
    let fx = &w.fx;
    w.participants();

    // (a) the local AI rewrites the bug text.
    let id = World::add_bug(&fx.main_db, fx.main_repo, "original text");
    w.sync_owner();
    let path = fx.main_dir.join("docs/bug-reports.md");
    let original = fs::read_to_string(&path).unwrap();
    let edited = original.replace("original text", "local AI changed it");
    assert!(edited.contains("local AI changed it"));
    fs::write(&path, &edited).unwrap();
    let held = w.sync_owner();
    assert!(
        held.errors.iter().any(|issue| {
            issue
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("protected bug data"))
        }),
        "{:?}",
        held.errors
    );
    let got = fx
        .main_db
        .get_bug_by_display_id(fx.main_repo, &id)
        .unwrap()
        .unwrap();
    assert_eq!(got.description, "original text");
    let file = w.owner_file("docs/bug-reports.md");
    assert_eq!(file, edited);
    // The edit never became history, locally or on the remote.
    for dir in [&fx.main_dir, &fx.origin] {
        assert_eq!(
            g(
                dir,
                &["log", "--all", "-S", "local AI changed it", "--oneline"]
            ),
            ""
        );
    }
    fs::write(&path, original).unwrap();
    w.sync_helper();
    assert!(w
        .helper_file("docs/bug-reports.md")
        .contains("original text"));

    // (b) the helper rewords their own task.
    w.helper_work();
    w.sync_helper();
    assert_eq!(
        task_db_description(&fx.main_db, fx.main_repo, "T-500000").as_deref(),
        Some("helper task")
    );
    edit_line(&fx.helper_dir, "docs/todo.md", "T-500000", |l| {
        l.replace("helper task", "reworded by the helper")
    });
    w.sync_helper();
    w.sync_owner();
    assert_eq!(
        todo_field(&w.owner_file("docs/todo.md"), "T-500000", 1).as_deref(),
        Some("reworded by the helper")
    );
    // The tasks table (what the TasksTab shows) takes the new text too, and the
    // disk run of the tab does not bring the old one back.
    assert_eq!(
        task_db_description(&fx.main_db, fx.main_repo, "T-500000").as_deref(),
        Some("reworded by the helper")
    );
    w.open_owner();
    assert_eq!(
        task_db_description(&fx.main_db, fx.main_repo, "T-500000").as_deref(),
        Some("reworded by the helper")
    );
    w.check_origin();
}

// ---------------------------------------------------------------------------
// Verification 7
// ---------------------------------------------------------------------------

/// Verification 7: the owner commits code on `dev` and does not push; the
/// helper pushes a task. Both sides appended to the end of `todo.md`, which
/// only the registered driver (merging by id) can resolve. T-000248: the
/// owner's sync now runs that very merge itself -- the driver resolves
/// `todo.md` by id, the merge commit lands on `dev` and the shared half is
/// published in the same pass (T-000256: shared-only, so the private
/// `src.rs` stays local), master is untouched and every remote ref only
/// moved forward. The Merge button is left with nothing to do.
///
/// The driver in the clones is the app executable in production. A unit test
/// runs inside the test harness, which is not the app; see `arm_driver` for how
/// the very same driver code runs inside a real `git merge` here. The real
/// binary in a real `git merge` is covered by `tests/merge_driver_git.rs`.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn v7_unpushed_code_and_a_helpers_push_auto_merge_by_id() {
    use crate::sync::edit_clocks::{
        compact_ledger_path, parse_protocol, row_key, ClockLedger, COMPACT_CHRONOLOGY_VERSION,
    };

    let w = World::new();
    let fx = &w.fx;
    w.participants();
    let _production_writer = fixture_writer_version_guard(env!("CARGO_PKG_VERSION"));
    let marker = fx.remote_file("dev", ".sdh/protocol.json").unwrap();
    assert_eq!(
        parse_protocol(marker.as_bytes()).unwrap().chronology,
        COMPACT_CHRONOLOGY_VERSION
    );

    // The owner's local commit: code and a task, at the end of todo.md.
    append(
        &fx.main_dir,
        "docs/todo.md",
        &task_line("T-000010", "owner task", "open"),
    );
    write(&fx.main_dir, "src.rs", "fn main() {}\n");
    g(&fx.main_dir, &["add", "src.rs", "docs/todo.md"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "code and a task"]);
    let private_tip = g(&fx.main_dir, &["rev-parse", "HEAD"]);
    let owner_edit_time = g(&fx.main_dir, &["show", "-s", "--format=%at", &private_tip])
        .parse::<i64>()
        .unwrap();

    // The helper pushes a task, also at the end of the file.
    append(
        &fx.helper_dir,
        "docs/todo.md",
        &task_line("T-500000", "helper task", "open"),
    );
    w.sync_helper();
    let old_dev = fx.remote_rev("dev").unwrap();
    assert!(fx
        .remote_file("dev", "docs/todo.md")
        .unwrap()
        .contains("T-500000"));
    let clock = compact_ledger_path("docs/todo.md").unwrap();
    let remote_clock = || {
        let bytes = fx.remote_file("dev", &clock).unwrap();
        ClockLedger::parse_at(bytes.as_bytes(), &clock).unwrap()
    };
    let helper_key = row_key("T-500000");
    let original_helper_stamp = remote_clock().get(&helper_key).unwrap().clone();

    // The registered driver is the shim for this clone (see `arm_driver`).
    assert!(g(&fx.main_dir, &["config", "--get", "merge.sdh.driver"]).contains("sdh-shim"));

    let out = w.sync_owner();
    // No manual gate: the sync merged the divergence through the driver.
    assert_eq!(fx.main_status(), None);
    assert!(out
        .errors
        .iter()
        .all(|i| i.code != crate::models::SyncIssueCode::SharedNeedsManualMerge));
    let todo = w.owner_file("docs/todo.md");
    no_markers(&todo);
    assert!(
        todo.contains("T-000010") && todo.contains("T-500000"),
        "{}",
        todo
    );
    assert_eq!(
        g(&fx.main_dir, &["rev-list", "--parents", "-n", "1", "HEAD"])
            .split(' ')
            .count(),
        3,
        "a merge commit"
    );

    // The merge was pushed in the same pass: a fast-forward of the remote's
    // dev, master untouched.
    let new_dev = fx.remote_rev("dev").unwrap();
    assert_ne!(new_dev, old_dev);
    g(
        &fx.main_dir,
        &["merge-base", "--is-ancestor", &private_tip, "HEAD"],
    );
    assert_eq!(
        g_may_fail(
            &fx.main_dir,
            &["merge-base", "--is-ancestor", &private_tip, &new_dev],
        )
        .status
        .code(),
        Some(1),
        "shared publication must not expose the owner's private history"
    );
    g(
        &fx.origin,
        &["merge-base", "--is-ancestor", &old_dev, &new_dev],
    );
    assert!(
        fx.remote_file("dev", "src.rs").is_none(),
        "T-000256: the owner's private file stays local — the publication \
         is shared-only; the merge's shared half rides the detached commit"
    );
    let remote_todo = fx.remote_file("dev", "docs/todo.md").unwrap();
    assert!(remote_todo.contains("T-000010") && remote_todo.contains("T-500000"));
    let published_clock = remote_clock();
    assert_eq!(
        published_clock.get(&helper_key),
        Some(&original_helper_stamp)
    );
    let owner_stamp = published_clock.get(&row_key("T-000010")).unwrap();
    assert_eq!(owner_stamp.t, owner_edit_time);
    assert!(owner_stamp.src.starts_with("w2:") && !owner_stamp.del);
    assert_eq!(
        fx.remote_rev("master").unwrap(),
        w.master0,
        "master is untouched"
    );

    // Test the same publication parent with either a foreign path or a
    // different author time. Neither input can authorize binding adoption.
    let unchanged_head = g(&fx.main_dir, &["rev-parse", "HEAD"]);
    let clock_bytes = published_clock.serialize().unwrap().into_bytes();
    let mut different_time = published_clock.clone();
    different_time
        .entries
        .get_mut(&row_key("T-000010"))
        .unwrap()
        .t += 1;
    let change = |path: &str, bytes| crate::git_sync::FileChange {
        rel_path: PathBuf::from(path),
        content: Some(crate::git_sync::FileContent::Bytes(bytes)),
    };
    let todo_bytes = remote_todo.into_bytes();
    for changes in [
        vec![
            change("docs/todo.md", todo_bytes.clone()),
            change(&clock, clock_bytes),
            change("src.rs", b"foreign source\n".to_vec()),
        ],
        vec![
            change("docs/todo.md", todo_bytes),
            change(&clock, different_time.serialize().unwrap().into_bytes()),
        ],
    ] {
        let invalid = crate::git_sync::commit_files_onto_rev(
            &gb(),
            &fx.main_dir,
            &old_dev,
            &changes,
            "chore(sdh-sync): sync shared files\n\nSDH-Participant: owner",
            crate::sync::autocommit::SDH_COMMIT_NAME,
            crate::sync::autocommit::SDH_COMMIT_EMAIL,
        )
        .unwrap()
        .unwrap();
        g(
            &fx.main_dir,
            &["update-ref", "refs/remotes/origin/dev", &invalid, &new_dev],
        );
        assert!(merge_shared_upstream(&fx.main_db, &gb(), fx.main_repo).is_err());
        assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), unchanged_head);
        g(
            &fx.main_dir,
            &["update-ref", "refs/remotes/origin/dev", &new_dev, &invalid],
        );
    }

    // Adopt the proved detached binding once; subsequent sync is a no-op.
    let res = merge_shared_upstream(&fx.main_db, &gb(), fx.main_repo).unwrap_or_else(|error| {
        let local = g(&fx.main_dir, &["rev-parse", "HEAD"]);
        let raw = g(&fx.main_dir, &["show", &format!("{local}:{clock}")]);
        let local_clock = ClockLedger::parse_at(raw.as_bytes(), &clock).unwrap();
        let local_todo = g(&fx.main_dir, &["rev-parse", &format!("{local}:docs/todo.md")]);
        let published_todo = g(&fx.origin, &["rev-parse", &format!("{new_dev}:docs/todo.md")]);
        let owner_key = row_key("T-000010");
        panic!(
            "{error}\nlocal {local} (todo {local_todo}): owner={:?}, helper={:?}\npublished {new_dev} (todo {published_todo}): owner={:?}, helper={:?}",
            local_clock.get(&owner_key),
            local_clock.get(&helper_key),
            published_clock.get(&owner_key),
            published_clock.get(&helper_key),
        );
    });
    assert_eq!(res.outcome, "merged", "{:?}", res);
    let res = merge_shared_upstream(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert_eq!(res.outcome, "up_to_date", "{:?}", res);
    let merges = g(&fx.main_dir, &["rev-list", "--merges", "--count", "HEAD"]);
    w.sync_owner();
    assert_eq!(
        g(&fx.main_dir, &["rev-list", "--merges", "--count", "HEAD"]),
        merges,
        "a repeated sync must not create another merge"
    );

    // The helper receives the merged file.
    w.settle();
    let helper_todo = w.helper_file("docs/todo.md");
    no_markers(&helper_todo);
    assert!(
        helper_todo.contains("T-000010") && helper_todo.contains("T-500000"),
        "{}",
        helper_todo
    );
    g(&fx.main_dir, &["fetch", "-q", "origin"]);
    let published_heads = g(
        &fx.origin,
        &["for-each-ref", "--format=%(objectname)", "refs/heads"],
    );
    for head in published_heads.lines() {
        assert_eq!(
            g_may_fail(
                &fx.main_dir,
                &["merge-base", "--is-ancestor", &private_tip, head]
            )
            .status
            .code(),
            Some(1),
            "private source commit must stay out of every published branch after retry"
        );
    }
    w.check_origin();
}

// ---------------------------------------------------------------------------
// Verification 11
// ---------------------------------------------------------------------------

/// Verification 11: the owner switches the mode off. `.sdh/` is gone from
/// origin/dev and from the owner's tree, the owner's repo is ordinary, and the
/// helper's next syncs raise no status and leave every row of the helper's
/// database intact; the repo is ordinary for the helper (no role) and its branch
/// no longer carries `.sdh/` (BUG-3, below).
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn v11_switching_off_removes_sdh_and_the_helpers_repo_is_ordinary_again() {
    let w = World::new();
    let fx = &w.fx;
    w.participants();
    let own = World::add_bug(&fx.main_db, fx.main_repo, "owner bug");
    w.sync_owner();
    w.sync_helper();
    w.helper_work();
    w.sync_helper();
    w.open_helper();
    assert_eq!(
        shared_role(&fx.helper_db, fx.helper_repo).as_deref(),
        Some("contributor")
    );
    let rows = |db: &AppDb, repo: i64| {
        let tasks: Vec<String> = db
            .list_tasks_by_repo(repo, "todo")
            .unwrap()
            .into_iter()
            .map(|t| format!("{}|{}|{:?}", t.task_id, t.description, t.status))
            .collect();
        let bugs: Vec<String> = db
            .list_bugs_for_md(repo)
            .unwrap()
            .into_iter()
            .map(|b| format!("{}|{}|{}", b.display_id, b.description, b.status))
            .collect();
        (tasks, bugs)
    };
    let before = rows(&fx.helper_db, fx.helper_repo);
    assert!(before.0.iter().any(|t| t.starts_with("T-500000")));
    assert!(before.1.iter().any(|b| b.starts_with("B-500000")));
    assert!(before.1.iter().any(|b| b.starts_with(own.as_str())));

    let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(res.pushed, "{:?}", res);
    w.check_origin();
    let files = tracked(&fx.origin, "dev");
    assert!(
        !files.iter().any(|f| f.starts_with(".sdh/")),
        ".sdh is gone from origin/dev: {:?}",
        files
    );
    assert!(!fx.main_dir.join(".sdh").exists());
    let st = fx.main_db.get_shared_state(fx.main_repo).unwrap();
    assert!(!st.shared_mode && st.shared_role.is_none());
    // The owner's repo is ordinary and syncs as before.
    w.sync_owner();
    assert_eq!(fx.main_status(), None);

    // The helper's next sync.
    w.sync_helper();
    assert_eq!(shared_role(&fx.helper_db, fx.helper_repo), None);
    assert_eq!(fx.helper_status(), None);
    assert_eq!(
        rows(&fx.helper_db, fx.helper_repo),
        before,
        "the helper's rows survive"
    );
    w.sync_helper();
    w.sync_helper();
    assert_eq!(shared_role(&fx.helper_db, fx.helper_repo), None);
    assert_eq!(fx.helper_status(), None);
    assert_eq!(rows(&fx.helper_db, fx.helper_repo), before);
    assert_no_sdh_anywhere(&w);
    w.check_origin();
}

// ---------------------------------------------------------------------------
// The guard
// ---------------------------------------------------------------------------

/// Guard: through a whole life of the feature -- enable, join, work on both
/// sides, a concurrent edit, a manual merge, switching off -- nothing ever
/// writes `refs/heads/master` or `main` on the remote, deletes a ref or moves
/// one except forward. The remote's own `update` hook refuses and records any
/// such update (checked after every sync by `World::check_origin`); this test
/// also compares the end state with the start.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn guard_nothing_ever_writes_master_or_main_or_forces_the_remote() {
    let w = World::new();
    let fx = &w.fx;
    let start = w.origin_refs();
    w.shared_tasks();
    w.helper_work();
    edit_line(&fx.main_dir, "docs/todo.md", "T-000002", |l| {
        l.replace("second task", "owner")
    });
    edit_line(&fx.helper_dir, "docs/todo.md", "T-000003", |l| {
        l.replace("third task", "helper")
    });
    w.settle();
    write(&fx.main_dir, "src.rs", "fn main() {}\n");
    g(&fx.main_dir, &["add", "src.rs"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "code"]);
    append(
        &fx.helper_dir,
        "docs/todo.md",
        &task_line("T-500001", "later", "open"),
    );
    w.sync_helper();
    w.sync_owner();
    if fx.main_status().as_deref() == Some("needs_manual_merge") {
        merge_shared_upstream(&fx.main_db, &gb(), fx.main_repo).unwrap();
    }
    w.settle();
    disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    w.sync_owner();
    w.sync_helper();
    w.sync_helper();

    let end = w.origin_refs();
    assert_eq!(end.get("refs/heads/master"), start.get("refs/heads/master"));
    assert_eq!(
        end.get("refs/heads/master").map(String::as_str),
        Some(w.master0.as_str())
    );
    assert!(!end.contains_key("refs/heads/main"));
    for (r, old) in &start {
        let new = end.get(r).unwrap_or_else(|| panic!("{} deleted", r));
        g(&fx.origin, &["merge-base", "--is-ancestor", old, new]);
    }
    for r in end.keys() {
        assert!(
            r == "refs/heads/dev" || r == "refs/heads/master" || r == "refs/heads/helper-dev",
            "unexpected ref {}",
            r
        );
    }
    let log = fs::read_to_string(&w.hook_log).unwrap_or_default();
    assert!(log.trim().is_empty(), "{}", log);
}

// ---------------------------------------------------------------------------
// BUG-1 (found by these scenarios, fixed)
// ---------------------------------------------------------------------------

/// BUG-1 (fixed, Р16). A contributor's project sync used to render the rule
/// copies into `docs/sdh_skills/` of the shared clone, where they stayed
/// untracked (only the owner commits them); the owner's committed copies then
/// could not be fast-forwarded in -- `git merge --ff-only` refused ("untracked
/// working tree files would be overwritten"), the sync reported a false
/// `needs_manual_merge` and the helper never got the owner's files again. Now a
/// contributor's / pending helper's install renders nothing there, and copies an
/// earlier run left untracked are removed.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn bug1_a_contributors_rendered_skills_do_not_block_the_fast_forward() {
    let w = World::new();
    w.owner_shares();
    w.request_join();
    w.sync_owner();
    w.approve_helper();
    w.sync_owner();
    w.sync_helper(); // contributor: renders no rule copies, pushes its branch
    w.sync_owner(); // plumbs the owner's files (with the skills) into it
    w.sync_helper(); // must fast-forward onto them
    assert_eq!(w.fx.helper_status(), None);
    assert!(w.helper_file(".sdh/project.json").contains("\"Owner\""));
    // The owner's committed copies are what the helper's clone holds, tracked.
    assert!(tracked(&w.fx.helper_dir, "HEAD")
        .iter()
        .any(|f| f.starts_with("docs/sdh_skills/sdh-")));
}

/// T-000224 (Р16, the owner's decision В4). Rules follow the owner at a
/// contributor: copies an earlier run rendered untracked into the clone are
/// removed (so the fast-forward goes through), the owner's committed text of a
/// rule that differs from the helper's canon becomes the helper's canon -- custom,
/// with a `taken` event naming the owner -- and is rendered to `~/.claude`, the
/// rule is locked in the app while the repo is shared, and switching sharing off
/// unlocks it, the text staying.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn the_owners_rule_canon_reaches_a_contributor_and_is_released_on_switch_off() {
    const FILE: &str = "skill.sdh-debugging.md.tmpl";
    const OWNER_TEXT: &str = "# The owner's own debugging rule
";
    let w = World::new();
    // Before the join an earlier version of the app rendered the rules here.
    write(
        &w.fx.helper_dir,
        "docs/sdh_skills/sdh-debugging.md",
        "RENDERED BEFORE THE JOIN
",
    );
    write(
        &w.fx.helper_dir,
        "docs/sdh_skills/sdh-retro.md",
        "RENDERED BEFORE THE JOIN
",
    );
    w.fx.main_db
        .upsert_template_file("_global", FILE, OWNER_TEXT, true)
        .unwrap();

    w.join();

    assert_eq!(w.fx.helper_status(), None);
    let db = &w.fx.helper_db;
    assert!(tracked(&w.fx.helper_dir, "HEAD")
        .iter()
        .any(|f| f == "docs/sdh_skills/sdh-retro.md"));
    assert_eq!(
        w.helper_file("docs/sdh_skills/sdh-debugging.md"),
        OWNER_TEXT
    );
    let canon = db.get_template_file("_global", FILE).unwrap().unwrap();
    assert_eq!(canon.content, OWNER_TEXT);
    assert!(canon.is_custom);
    // Only the rule whose text differs was taken, with the owner's name.
    let origin = db.latest_origin_event("sdh-debugging").unwrap().unwrap();
    assert_eq!(origin.kind, "taken");
    assert_eq!(origin.note.as_deref(), Some("canon of main Owner"));
    assert!(db.latest_origin_event("sdh-retro").unwrap().is_none());
    assert_eq!(
        crate::sync::shared_canon::follows_main(db, "sdh-debugging").as_deref(),
        Some("Owner")
    );
    // An unchanged rule is the owner's as well, only nothing was taken for it.
    assert_eq!(
        crate::sync::shared_canon::follows_main(db, "sdh-retro").as_deref(),
        Some("Owner")
    );
    // Delivered to the helper's other targets as well.
    let global = w
        .helper_home
        .path()
        .join(".claude/skills/sdh-debugging/SKILL.md");
    assert_eq!(fs::read_to_string(global).unwrap(), OWNER_TEXT);
    // The CLAUDE.md section tells the helper whose repo it is and his band.
    let claude = w.helper_file("CLAUDE.md");
    assert!(claude.contains("## Shared repo"), "{}", claude);
    assert!(claude.contains("Owner: `Owner`"), "{}", claude);
    assert!(claude.contains("`500000`–`599999`"), "{}", claude);
    // Nothing of this is left to commit by hand.
    assert!(g(
        &w.fx.helper_dir,
        &["status", "--porcelain", "docs/sdh_skills"]
    )
    .is_empty());
    w.check_origin();

    // The owner switches sharing off: the helper's repo is ordinary again, the
    // rule is editable, and its text is the helper's own canon now.
    let res = disable_shared_mode(&w.fx.main_db, &gb(), w.fx.main_repo).unwrap();
    assert!(res.pushed, "{:?}", res);
    w.sync_owner();
    w.sync_helper();
    w.sync_helper();
    assert_eq!(shared_role(&w.fx.helper_db, w.fx.helper_repo), None);
    assert_eq!(
        crate::sync::shared_canon::follows_main(db, "sdh-debugging"),
        None
    );
    let kept = db.get_template_file("_global", FILE).unwrap().unwrap();
    assert_eq!((kept.content.as_str(), kept.is_custom), (OWNER_TEXT, true));
    w.check_origin();
}

// ---------------------------------------------------------------------------
// BUG-2 and BUG-3 (found by these scenarios, fixed)
// ---------------------------------------------------------------------------

/// BUG-2, minimal repro (fixed). Not a shared-mode defect: the tasks table mirrored status, source and version of a
/// task but never its description, effort or priority after the row is
/// inserted. The TasksTab reads that table, so a description reworded in
/// `todo.md` -- by a local AI in an ordinary repo, or by a helper's commit in a
/// shared one (items 4 and 6 of the spec) -- shows the OLD text there while the
/// file has the new one.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn bug2_a_reworded_task_description_reaches_the_tasks_table() {
    let fx = two_installs();
    write(&fx.main_dir, "docs/todo.md", &todo(&["T-000002"]));
    crate::sync::tasks::sync_tasks_for_repo(&fx.main_db, fx.main_repo).unwrap();
    assert_eq!(
        task_db_description(&fx.main_db, fx.main_repo, "T-000002").as_deref(),
        Some("task T-000002")
    );
    write(
        &fx.main_dir,
        "docs/todo.md",
        &todo(&["T-000002"]).replace("task T-000002", "reworded"),
    );
    crate::sync::tasks::sync_tasks_for_repo(&fx.main_db, fx.main_repo).unwrap();
    assert_eq!(
        task_db_description(&fx.main_db, fx.main_repo, "T-000002").as_deref(),
        Some("reworded")
    );
}

/// `.sdh/` is nowhere on the helper's side any more: not in the work tree, not
/// in the local or the remote copy of its branch, not on origin's dev.
fn assert_no_sdh_anywhere(w: &World) {
    // The helper's local branch from its clone; the remote's branches straight
    // from the bare origin, not from the clone's remote-tracking refs.
    for (what, rev, dir) in [
        ("local helper-dev", "helper-dev", &w.fx.helper_dir),
        ("origin helper-dev", "helper-dev", &w.fx.origin),
        ("origin dev", "dev", &w.fx.origin),
    ] {
        let files = tracked(dir, rev);
        assert!(
            !files.iter().any(|f| f.starts_with(".sdh/")),
            "{} still tracks .sdh: {:?}",
            what,
            files
        );
    }
    assert!(!w.fx.helper_dir.join(".sdh").join("project.json").exists());
}

/// BUG-3 (fixed). The owner switches the mode off. `.sdh/` used to be deleted on
/// `dev` only; the helper's own branch kept `.sdh/project.json`, discovery read
/// the work-tree file first and found it valid, so the helper stayed a
/// contributor for good. Now the owner removes it from every participant branch
/// too, the contributor reads the switch-off from origin's dev, and the branch
/// no longer carries the file after a round.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn bug3_switching_off_makes_the_helpers_repo_ordinary_again() {
    let w = World::new();
    w.participants();
    assert_eq!(
        shared_role(&w.fx.helper_db, w.fx.helper_repo).as_deref(),
        Some("contributor")
    );
    let res = disable_shared_mode(&w.fx.main_db, &gb(), w.fx.main_repo).unwrap();
    assert!(res.pushed, "{:?}", res);
    // The owner's deletion reached the participant branch on the remote.
    assert!(!tracked(&w.fx.origin, "helper-dev")
        .iter()
        .any(|f| f.starts_with(".sdh/")));
    w.sync_owner();
    w.sync_helper();
    w.sync_helper();
    assert_eq!(shared_role(&w.fx.helper_db, w.fx.helper_repo), None);
    assert_eq!(w.fx.helper_status(), None);
    assert_no_sdh_anywhere(&w);
    w.check_origin();
}

/// BUG-3, contributor side alone: the owner's switch-off could not reach the
/// helper's branch (here: the owner's structure no longer listed the
/// participant when sharing was switched off). The helper's sync reads the
/// switch-off from origin's dev, clears the role and deletes the stale file from
/// its own branch -- committed on the current branch and pushed -- so a later
/// pull request from it cannot switch sharing back on in dev.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn bug3_the_contributor_drops_a_stale_structure_the_owner_could_not_remove() {
    let w = World::new();
    w.participants();
    // The owner's switch-off does not know the participant's branch.
    let path = w.fx.main_dir.join(".sdh").join("project.json");
    let mut v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    v["participants"] = serde_json::json!([]);
    fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    let res = disable_shared_mode(&w.fx.main_db, &gb(), w.fx.main_repo).unwrap();
    assert!(res.pushed, "{:?}", res);
    assert!(
        tracked(&w.fx.origin, "helper-dev")
            .iter()
            .any(|f| f == ".sdh/project.json"),
        "the owner left the participant branch alone"
    );

    w.sync_helper();
    assert_eq!(shared_role(&w.fx.helper_db, w.fx.helper_repo), None);
    assert_eq!(w.fx.helper_status(), None);
    assert_no_sdh_anywhere(&w);
    w.sync_helper();
    assert_eq!(shared_role(&w.fx.helper_db, w.fx.helper_repo), None);
    w.check_origin();
}

// ---------------------------------------------------------------------------
// T-000243: docs/superpowers/ in the shared set
// ---------------------------------------------------------------------------

/// `git check-ignore -v` of one path: `None` when nothing ignores it. Judges
/// the rules only (`--no-index`), like the product's own probe.
fn ignored(dir: &Path, path: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["check-ignore", "-v", "--no-index", "--", path])
        .current_dir(dir)
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// T-000243: `tracked` of a branch that may not exist yet (a branch not born on
/// the remote carries nothing by definition, and `tracked` asserts git's exit
/// code).
fn no_specs_on(fx: &TwoInstalls, rev: &str) {
    if fx.remote_rev(rev).is_none() {
        return;
    }
    let files = tracked(&fx.origin, rev);
    assert!(
        files.iter().all(|f| !f.starts_with("docs/superpowers/")),
        "{} carries specs: {:?}",
        rev,
        files
    );
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
fn chronology_activates_and_recovers_large_shared_html_revisions() {
    use crate::sync::edit_clocks::{
        ledger_locations, parse_protocol, value_hash, ClockLedger, FILE_KEY,
    };

    const PATH: &str = "docs/superpowers/mockups/ui.html";
    const PROTOCOL: &str = ".sdh/protocol.json";
    const SIZE: usize = 6_721_247;
    const PREFIX: &str = "<!doctype html><html><head><title>Fixture</title></head><body><!--";
    const SUFFIX: &str = "--><main>Shared mockup</main></body></html>\n";
    let fx = two_installs();
    let git = gb();
    let owner = &fx.main_dir;
    let mut html = format!(
        "{PREFIX}{}{SUFFIX}",
        "a".repeat(SIZE - PREFIX.len() - SUFFIX.len())
    );
    assert_eq!(html.len(), SIZE);
    let historical_hash = value_hash(html.as_bytes());
    write(owner, PATH, &html);
    g(owner, &["add", "-f", "--", PATH]);
    g(
        owner,
        &[
            "commit",
            "-qm",
            "initial mockup",
            "--date=2026-01-01T00:00:00Z",
        ],
    );

    html.replace_range(PREFIX.len()..PREFIX.len() + 1, "b");
    let current_hash = value_hash(html.as_bytes());
    write(owner, PATH, &html);
    g(
        owner,
        &[
            "commit",
            "-qam",
            "revise mockup",
            "--date=2026-01-02T00:00:00Z",
        ],
    );
    let edit_time: i64 = g(owner, &["show", "-s", "--format=%at", "HEAD"])
        .parse()
        .unwrap();
    g(owner, &["push", "-q", "origin", "dev"]);

    set_repo_share_specs(&fx.main_db, fx.main_repo, true).unwrap();
    configure_shared_mode(&fx.main_db, &git, fx.main_repo, true, false).unwrap();
    maintain_chronology(&fx.main_db, &git, fx.main_repo);
    let status = maintenance_status(&fx.main_db, fx.main_repo);
    let protocol = fx
        .remote_file("dev", PROTOCOL)
        .unwrap_or_else(|| panic!("{status:?}"));
    let protocol = parse_protocol(protocol.as_bytes()).unwrap();
    assert!(matches!(protocol.chronology, 2 | 3), "{status:?}");
    let published = fx.remote_file("dev", PATH).unwrap();
    assert_eq!(published.len(), SIZE);
    assert_eq!(value_hash(published.as_bytes()), current_hash);
    assert_ne!(current_hash, historical_hash);
    let ledger = ledger_locations(PATH)
        .find_map(|path| {
            fx.remote_file("dev", &path)
                .map(|content| ClockLedger::parse_at(content.as_bytes(), &path).unwrap())
        })
        .expect("the shared mockup must have a chronology ledger");
    let stamp = ledger.get(FILE_KEY).unwrap();
    assert!(!stamp.del);
    assert_eq!(stamp.h, current_hash);
    assert_eq!(stamp.t, edit_time);
    assert!(stamp.src.starts_with("m:"), "{stamp:?}");
}

/// T-000243 Part 1, through the real sync (skeleton render included): while the
/// policy shares specs, the managed `.gitignore` of BOTH installs stops
/// ignoring the folder (the local-only docs stay ignored), the owner's specs,
/// plans and HTML mockups reach the contributor, and the contributor's own
/// plan travels back.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn t000243_specs_are_shared_end_to_end_while_the_flag_is_on() {
    let w = World::new();
    let fx = &w.fx;
    // The owner's specs exist before sharing is switched on (the dogfood case).
    write(
        &fx.main_dir,
        "docs/superpowers/specs/t-000243.md",
        "# the spec\n",
    );
    write(
        &fx.main_dir,
        "docs/superpowers/mockups/ui.html",
        "<html><body>mock</body></html>\n",
    );
    w.owner_shares();
    w.join_shared();
    w.settle();

    // The managed .gitignore of both installs stopped ignoring the shared
    // agent-material folders (T-000247: codex travels under the same flag).
    for text in [w.owner_file(".gitignore"), w.helper_file(".gitignore")] {
        for gated in ["docs/superpowers/", "docs/codex/"] {
            assert!(
                !text.lines().any(|l| l.trim() == gated),
                "the shared render must drop the {} ignore:\n{}",
                gated,
                text
            );
        }
    }
    // The folder really is visible to git, and the files arrived.
    for dir in [&fx.main_dir, &fx.helper_dir] {
        assert_eq!(
            ignored(dir, "docs/superpowers/specs/t-000243.md"),
            None,
            "nothing may ignore the specs anymore"
        );
    }
    assert!(fx
        .helper_dir
        .join("docs/superpowers/specs/t-000243.md")
        .is_file());
    assert!(fx
        .helper_dir
        .join("docs/superpowers/mockups/ui.html")
        .is_file());
    for rev in ["dev", "helper-dev"] {
        assert!(
            fx.remote_file(rev, "docs/superpowers/specs/t-000243.md")
                .is_some(),
            "{} lacks the spec",
            rev
        );
    }

    // The helper's own spec (a plan) travels back to the owner.
    write(
        &fx.helper_dir,
        "docs/superpowers/plans/impl.md",
        "# the plan\n",
    );
    w.settle();
    assert!(fx.main_dir.join("docs/superpowers/plans/impl.md").is_file());
    assert!(fx
        .remote_file("dev", "docs/superpowers/plans/impl.md")
        .is_some());
}

/// T-000243 Part 2, the owner's case, through the real sync: opting out BEFORE
/// the first specs commit keeps the folder ignored (`git check-ignore` answers
/// with the managed rule) and local on BOTH installs — nothing under
/// `docs/superpowers/` reaches origin/dev or the participant branch, no file is
/// ever tracked — while todo/done/bug-reports keep travelling. The helper's own
/// default-on database is overridden by the accepted structure before its
/// first render and commit.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn t000243_off_before_the_first_commit_keeps_specs_local_on_both_installs() {
    let w = World::new();
    let fx = &w.fx;
    // The owner's choice is stored before sharing is enabled — through the
    // guarded setter the checkbox itself calls (no warning note: this repo has
    // no user rule hiding the folder).
    assert!(set_repo_share_specs(&fx.main_db, fx.main_repo, false)
        .unwrap()
        .is_none());
    // T-000243 review: the spec files of BOTH installs exist BEFORE the first
    // sync that could commit them (the owner's enable sync, the helper's first
    // probe). Files written only after the join would leave the exposure
    // window of a first render / commit untested.
    write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
    write(&fx.helper_dir, "docs/superpowers/plans/y.md", "# y\n");

    w.owner_shares();
    // After the owner's first committing sync: nothing under the folder on any
    // branch the transport touches (helper-dev is not born yet).
    for rev in ["dev", "helper-dev"] {
        no_specs_on(fx, rev);
    }

    w.join_shared();
    // After the helper's join and the approval: still nothing, on either side.
    for rev in ["dev", "helper-dev"] {
        no_specs_on(fx, rev);
    }
    // Both folders stay ignored — the managed render answers for the rule on
    // both sides — and the helper's database still says the default on: the
    // accepted structure won before its first render and commit.
    for (dir, path) in [
        (&fx.main_dir, "docs/superpowers/specs/x.md"),
        (&fx.helper_dir, "docs/superpowers/plans/y.md"),
    ] {
        let v = ignored(dir, path).expect("the specs folder must stay ignored");
        assert!(v.contains("docs/superpowers/"), "{}", v);
    }
    assert!(
        fx.helper_db
            .get_shared_state(fx.helper_repo)
            .unwrap()
            .share_specs
    );

    w.sync_owner();
    w.sync_helper();
    w.sync_owner();

    // Nothing under the folder in origin/dev or the participant branch.
    for rev in ["dev", "helper-dev"] {
        no_specs_on(fx, rev);
    }
    // Never tracked on either clone.
    for dir in [&fx.main_dir, &fx.helper_dir] {
        assert!(g(dir, &["ls-files", "--", "docs/superpowers/"])
            .trim()
            .is_empty());
    }
    // The contributor-mode backbone is untouched by the flag.
    assert!(fx
        .remote_file("dev", "docs/done.md")
        .unwrap()
        .contains("T-000900"));
    assert!(w.helper_file("docs/done.md").contains("T-000900"));
    // The whole status may be dirty from .gitignore/.sdh/other documents, but
    // the specs themselves must not show up as pending content.
    assert!(g(
        &fx.main_dir,
        &["status", "--porcelain", "--", "docs/superpowers/"]
    )
    .trim()
    .is_empty());
    assert!(g(
        &fx.helper_dir,
        &["status", "--porcelain", "--", "docs/superpowers/"]
    )
    .trim()
    .is_empty());
}

/// T-000243 review (third pass): a shared repo WITHOUT an architectural role
/// publishes its specs policy too. `build_structure` used to drop a role-less
/// repo from `repos`, and a MISSING entry reads as the DEFAULT ON to a
/// contributor (`share_specs_for`) — so the owner's stored OFF never arrived,
/// the helper un-ignored `docs/superpowers/` and its own spec would have
/// travelled, while the owner's own install stayed OFF: a silent disagreement
/// between the two installs. The entry is normalized to the `other` role the
/// schema already knows; the OFF now reaches the helper before its first
/// render and commit, exactly like the test above.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn t000243_a_role_less_shared_repo_publishes_its_off_policy() {
    let w = World::new();
    let fx = &w.fx;
    // The shared repo has no architectural role at all (sharing does not
    // require one), and the owner opts out BEFORE enabling.
    fx.main_db
        .assign_repository(fx.main_repo, Some(fx.project_id), None)
        .unwrap();
    assert!(set_repo_share_specs(&fx.main_db, fx.main_repo, false)
        .unwrap()
        .is_none());
    write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
    write(&fx.helper_dir, "docs/superpowers/plans/y.md", "# y\n");

    w.owner_shares();
    // The published structure carries the repo — as `other` — with the OFF.
    let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
    assert!(published.contains("\"other\""), "{}", published);
    assert!(
        published.contains("\"share_specs\": false"),
        "{}",
        published
    );
    for rev in ["dev", "helper-dev"] {
        no_specs_on(fx, rev);
    }

    w.join_shared();
    // The helper's effective policy is the entry's OFF, not the missing-entry
    // default: nothing under the folder on any branch, never tracked, and the
    // managed render keeps ignoring it on BOTH installs.
    for rev in ["dev", "helper-dev"] {
        no_specs_on(fx, rev);
    }
    for (dir, path) in [
        (&fx.main_dir, "docs/superpowers/specs/x.md"),
        (&fx.helper_dir, "docs/superpowers/plans/y.md"),
    ] {
        let v = ignored(dir, path).expect("the specs folder must stay ignored");
        assert!(v.contains("docs/superpowers/"), "{}", v);
    }
    for dir in [&fx.main_dir, &fx.helper_dir] {
        assert!(g(dir, &["ls-files", "--", "docs/superpowers/"])
            .trim()
            .is_empty());
    }
    assert!(g(
        &fx.helper_dir,
        &["status", "--porcelain", "--", "docs/superpowers/"]
    )
    .trim()
    .is_empty());
    // The helper's database still holds its own default ON: the accepted
    // structure entry is what answered, never a local guess.
    assert!(
        fx.helper_db
            .get_shared_state(fx.helper_repo)
            .unwrap()
            .share_specs
    );
    // ... and the todo/done backbone still travels with the role-less repo.
    assert!(fx
        .remote_file("dev", "docs/done.md")
        .unwrap()
        .contains("T-000900"));
}

/// T-000243 review (second pass): a remote structure that phase A REFUSED
/// (here: malformed JSON on the pinned dev branch) must refuse the
/// `.gitignore` render of the SAME pass as well — the render used to re-read
/// the (stale but valid, default-ON) work-tree copy and write a shared-ON
/// `.gitignore` anyway, so the promised render refusal did not hold (only
/// phase B blocked). The helper has no `.gitignore` yet, so a render that ran
/// would create one: the assertion is that none is written and the refusal is
/// reported on the render itself.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn t000243_a_refused_remote_structure_refuses_the_gitignore_render() {
    let fx = two_installs();
    fx.make_participant();
    // The owner's authoritative copy on the dev branch goes bad; the helper's
    // work tree still holds the previous valid copy (the default ON).
    write(&fx.main_dir, ".sdh/project.json", "{ not json at all");
    g(&fx.main_dir, &["add", ".sdh"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "break the structure"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);

    let home = TempDir::new().unwrap();
    let res = run_project_sync_in(
        &fx.helper_db,
        fx.project_id,
        Some(home.path().to_path_buf()),
    )
    .unwrap();
    let refused = res
        .errors
        .iter()
        .find(|i| i.target.as_deref() == Some(".gitignore"))
        .expect("the refused structure must surface on the .gitignore render");
    assert!(
        refused
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("invalid JSON"),
        "{:?}",
        refused
    );
    // No shared-ON `.gitignore` was resolved from the stale work-tree copy.
    assert!(
        !fx.helper_dir.join(".gitignore").exists(),
        "the render must be skipped with an issue, never written from the stale policy"
    );
    // The same pass also marked the repo untrusted.
    assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));
}

/// T-000243 review (third pass): the shape of the two tests below. The shared
/// repo is a CONTRIBUTOR repo of its own project ("Acme", from the join);
/// the project synced here only renders it as the server repo of a CONNECTED
/// MICROSERVICE. Phase A is project-scoped, so the repo gets NO pass in that
/// run — the render must still resolve the specs policy from the
/// AUTHORITATIVE discovery (the fetched origin ref), never from the work-tree
/// copy alone, which may be stale.
fn microservice_consumer_project(fx: &TwoInstalls) -> i64 {
    let ms = fx
        .helper_db
        .create_project("Ms", None, "microservice")
        .unwrap();
    fx.helper_db
        .assign_repository(fx.helper_repo, Some(ms.id), Some("server"))
        .unwrap();
    let p = fx
        .helper_db
        .create_project("Consumer", None, "standard")
        .unwrap();
    fx.helper_db.connect_microservice(p.id, ms.id).unwrap();
    p.id
}

/// T-000243 review (third pass): a shared repo of ANOTHER project rendered by
/// this sync (connected microservice) has no phase-A pass; its render used to
/// read the WORK TREE alone, whose stale default-ON copy kept producing an ON
/// `.gitignore` after the owner's authoritative origin ref had said OFF. The
/// render now performs the same authoritative discovery phase A would have
/// run, under the render guard: the OFF wins and the folder stays ignored.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn t000243_another_projects_shared_repo_follows_the_authoritative_off() {
    let fx = two_installs();
    fx.make_participant();
    // A real template, so a shared-ON render would visibly DROP the specs
    // ignore line and an OFF render keeps it.
    crate::template_seeder::seed_bundled_templates(&fx.helper_db).unwrap();
    // The stale work-tree copy: the default-ON structure the join published,
    // exactly what an install that has not run its own project's sync since
    // holds on disk.
    let on_copy = fx
        .remote_file("dev", ".sdh/project.json")
        .expect("the join published a structure");
    assert!(on_copy.contains("\"share_specs\": true"), "{}", on_copy);

    // The owner opts out and publishes. The helper does NOT run its own
    // project's sync — it only fetches, exactly what that sync would start
    // with — so its work tree keeps the stale copy while the remote-tracking
    // ref carries the OFF structure.
    set_repo_share_specs(&fx.main_db, fx.main_repo, false).unwrap();
    fx.sync_main();
    g(&fx.helper_dir, &["fetch", "-q", "origin"]);
    write(&fx.helper_dir, ".sdh/project.json", &on_copy);
    assert!(fx
        .remote_file("dev", ".sdh/project.json")
        .unwrap()
        .contains("\"share_specs\": false"));

    // The helper syncs the unrelated project that renders the shared repo as
    // a connected microservice's server repo — no phase-A pass for it.
    let p = microservice_consumer_project(&fx);
    let home = TempDir::new().unwrap();
    let res = run_project_sync_in(&fx.helper_db, p, Some(home.path().to_path_buf())).unwrap();
    let render_issues: Vec<_> = res
        .errors
        .iter()
        .filter(|i| i.target.as_deref() == Some(".gitignore"))
        .collect();
    assert!(render_issues.is_empty(), "{:?}", render_issues);

    // The render followed the authoritative OFF, not the stale work-tree ON:
    // the managed block keeps ignoring the folder (a work-tree ON would have
    // dropped the line) and git agrees.
    let gi = fs::read_to_string(fx.helper_dir.join(".gitignore")).unwrap_or_default();
    assert!(
        gi.lines().any(|l| l.trim() == "docs/superpowers/"),
        "the render must follow the authoritative OFF:\n{}",
        gi
    );
    write(&fx.helper_dir, "docs/superpowers/specs/mine.md", "# mine\n");
    let v = ignored(&fx.helper_dir, "docs/superpowers/specs/mine.md")
        .expect("the specs folder must stay ignored");
    assert!(v.contains("docs/superpowers/"), "{}", v);
}

/// T-000243 review (third pass): the same cross-project route with a
/// MALFORMED authoritative copy — the render must be REFUSED with an issue
/// (skip the `.gitignore` write), never fall back to the stale work-tree
/// policy, exactly like the in-project pass of
/// `t000243_a_refused_remote_structure_refuses_the_gitignore_render`.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn t000243_another_projects_shared_repo_refuses_its_render_on_a_refused_structure() {
    let fx = two_installs();
    fx.make_participant();
    crate::template_seeder::seed_bundled_templates(&fx.helper_db).unwrap();
    // The stale work-tree copy the helper still holds (see the test above).
    let on_copy = fx
        .remote_file("dev", ".sdh/project.json")
        .expect("the join published a structure");
    // The authoritative copy on the dev branch goes bad; the helper only
    // fetches — never runs the sync of the repo's own project.
    write(&fx.main_dir, ".sdh/project.json", "{ not json at all");
    g(&fx.main_dir, &["add", ".sdh"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "break the structure"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    g(&fx.helper_dir, &["fetch", "-q", "origin"]);
    write(&fx.helper_dir, ".sdh/project.json", &on_copy);

    let p = microservice_consumer_project(&fx);
    let home = TempDir::new().unwrap();
    let res = run_project_sync_in(&fx.helper_db, p, Some(home.path().to_path_buf())).unwrap();
    let refused = res
        .errors
        .iter()
        .find(|i| i.target.as_deref() == Some(".gitignore"))
        .expect("the refused structure must surface on the .gitignore render");
    assert!(
        refused
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("invalid JSON"),
        "{:?}",
        refused
    );
    // No `.gitignore` at all was written from the stale work-tree policy (the
    // seeded template would have produced one had the render run).
    assert!(
        !fx.helper_dir.join(".gitignore").exists(),
        "the render must be skipped with an issue, never written from the stale policy"
    );
}

// ---------------------------------------------------------------------------
// T-000245: announcements on the shared transport
// ---------------------------------------------------------------------------

/// A non-shared microservice attached to the owner's project — the announce
/// sender of the ms → parent lane; the shared repo (role server) is its
/// parent. Returns (ms repo dir, its canonical name for the outbox folder).
fn attach_announce_sender(w: &World) -> (PathBuf, String) {
    let ms_dir = w.fx._tmp.path().join("ms");
    fs::create_dir_all(&ms_dir).unwrap();
    write(&ms_dir, "README.md", "ms\n");
    let ms_proj =
        w.fx.main_db
            .create_project("Ms", None, "microservice")
            .unwrap();
    w.fx.main_db
        .upsert_repository("Owner/ms", None, None, None, None, None)
        .unwrap();
    let ms_repo = w.fx.main_db.get_repository_by_name("Owner/ms").unwrap().id;
    w.fx.main_db
        .set_repo_local_path(ms_repo, Some(ms_dir.to_str().unwrap()))
        .unwrap();
    w.fx.main_db
        .assign_repository(ms_repo, Some(ms_proj.id), Some("server"))
        .unwrap();
    w.fx.main_db
        .connect_microservice(w.fx.project_id, ms_proj.id)
        .unwrap();
    (ms_dir, "api".to_string()) // the shared repo's canonical name
}

fn announce_body(dir: &Path, peer: &str) -> PathBuf {
    dir.join("docs/InOutBox")
        .join("outbox")
        .join(peer)
        .join("ANNOUNCE-001_break.md")
}

fn announce_ack_dir(dir: &Path, peer: &str) -> PathBuf {
    dir.join("docs/InOutBox")
        .join("inbox")
        .join(peer)
        .join("ANNOUNCE-001_break.md.ack")
}

fn drop_marker(ack_dir: &Path, key: &str) {
    fs::create_dir_all(ack_dir).unwrap();
    write(ack_dir, key, "");
}

/// T-000245: a shared recipient's announcement collects one marker per roster
/// login and closes only when EVERY expected reader acknowledged — the
/// per-participant ack the shared dev branch always needed.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_shared_announcement_waits_for_every_participants_marker() {
    let w = World::new();
    let (ms_dir, peer) = attach_announce_sender(&w);
    w.participants();

    // The ms's agent publishes — its own outbox, recipient = shared "api".
    let body = announce_body(&ms_dir, &peer);
    fs::create_dir_all(body.parent().unwrap()).unwrap();
    fs::write(
        &body,
        "# ANNOUNCE-001: cache TTL\n\n## Why this matters to you\n\nTune retries.\n",
    )
    .unwrap();

    w.sync_owner(); // delivers to the shared inbox
    w.sync_helper(); // dev → the helper's tree
    assert!(
        w.helper_file("docs/InOutBox/inbox/ms/ANNOUNCE-001_break.md")
            .contains("ANNOUNCE-001"),
        "the body must reach every participant through dev"
    );
    // T-000336: no second copy at the legacy path. The owner still has one an
    // older version wrote.
    const LEGACY: &str = "docs/microservice-announcements/Ms/ANNOUNCE-001_break.md";
    assert_eq!(w.helper_file(LEGACY), "");
    let delivered = w.owner_file("docs/InOutBox/inbox/ms/ANNOUNCE-001_break.md");
    write(&w.fx.main_dir, LEGACY, &delivered);
    w.sync_owner(); // published long ago, as the older version did
    w.sync_helper();
    assert_eq!(w.helper_file(LEGACY), delivered);

    // The helper's agent acknowledges — an empty marker named by its login.
    drop_marker(&announce_ack_dir(&w.fx.helper_dir, "ms"), "helper");
    w.sync_helper(); // the marker rides helper-dev onto dev
    w.sync_owner(); // it lands in the owner's tree — but the owner has not read

    assert!(
        w.owner_file("docs/InOutBox/inbox/ms/ANNOUNCE-001_break.md")
            .contains("ANNOUNCE-001"),
        "one of two readers is not all — the body stays open"
    );

    // The owner's agent acknowledges too — now every login of the roster has.
    drop_marker(&announce_ack_dir(&w.fx.main_dir, "ms"), "Owner");
    w.sync_owner();

    assert!(
        w.owner_file("docs/InOutBox/inbox/ms/ANNOUNCE-001_break.md")
            .is_empty(),
        "fully acknowledged — the body closes"
    );
    assert!(
        !announce_ack_dir(&w.fx.main_dir, "ms").exists(),
        "the whole .ack/ group goes with the body"
    );
    assert!(
        !announce_body(&ms_dir, &peer).exists(),
        "the author's outbox copy goes with it"
    );

    w.sync_helper(); // the teardown reaches every participant
    assert!(w
        .helper_file("docs/InOutBox/inbox/ms/ANNOUNCE-001_break.md")
        .is_empty());
    assert!(!announce_ack_dir(&w.fx.helper_dir, "ms").exists());
    assert_eq!(
        w.owner_file(LEGACY),
        "",
        "the old copy retires with the pair"
    );

    // Idempotent: a repeated sync resurrects neither the body nor a marker.
    w.sync_owner();
    w.sync_helper();
    assert!(w
        .helper_file("docs/InOutBox/inbox/ms/ANNOUNCE-001_break.md")
        .is_empty());
    assert!(w
        .helper_file("docs/microservice-announcements/Ms/ANNOUNCE-001_break.md")
        .is_empty());
}

/// T-000245: editing the body resets the acknowledgements; a marker committed
/// against the old revision on a late branch can never confirm the new one.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_body_revision_resets_markers_across_the_shared_branch() {
    let w = World::new();
    let (ms_dir, peer) = attach_announce_sender(&w);
    w.participants();

    let body = announce_body(&ms_dir, &peer);
    fs::create_dir_all(body.parent().unwrap()).unwrap();
    fs::write(&body, "v1\n").unwrap();
    w.sync_owner();
    w.sync_helper();

    // The helper acks v1; the marker lands on dev.
    drop_marker(&announce_ack_dir(&w.fx.helper_dir, "ms"), "helper");
    w.sync_helper();
    w.sync_owner();
    assert!(announce_ack_dir(&w.fx.main_dir, "ms")
        .join("helper")
        .exists());

    // The author revises the body — every marker to v1 is invalid for v2.
    fs::write(&body, "v2\n").unwrap();
    w.sync_owner();
    assert!(
        w.owner_file("docs/InOutBox/inbox/ms/ANNOUNCE-001_break.md") == "v2\n",
        "v2 mirrors in"
    );
    assert!(
        !announce_ack_dir(&w.fx.main_dir, "ms").exists(),
        "the revision clears the .ack/ group on both copies"
    );

    w.sync_helper(); // the reset travels — the helper's marker is gone there too
    assert!(w.helper_file("docs/InOutBox/inbox/ms/ANNOUNCE-001_break.md") == "v2\n");
    assert!(
        !announce_ack_dir(&w.fx.helper_dir, "ms").exists(),
        "a stale marker must not survive on the participant's tree"
    );

    // A fresh marker against v2 is honoured; the owner reads it last, as above.
    drop_marker(&announce_ack_dir(&w.fx.helper_dir, "ms"), "helper");
    w.sync_helper();
    w.sync_owner(); // the marker merges onto dev — the owner has not read yet
    assert!(
        announce_ack_dir(&w.fx.main_dir, "ms")
            .join("helper")
            .exists(),
        "the fresh marker reaches the owner's tree before the close"
    );
    drop_marker(&announce_ack_dir(&w.fx.main_dir, "ms"), "Owner");
    w.sync_owner();
    assert!(
        w.owner_file("docs/InOutBox/inbox/ms/ANNOUNCE-001_break.md")
            .is_empty(),
        "both readers acked v2 — the pair closes"
    );
}

// ---------------------------------------------------------------------------
// T-000247: the codex mirror rides the shared transport
// ---------------------------------------------------------------------------

/// Registers a codex in the owner's portfolio and connects it to the shared
/// repo's project — the fixture equivalent of live Swan Practise → billing.
fn connect_svod(fx: &TwoInstalls) -> String {
    let codex = fx
        .main_db
        .create_project("Swan Practise", None, "codex")
        .unwrap();
    let svod = fx._tmp.path().join("svod");
    write(&svod, "practices/rules/no-unwrap.md", "do not unwrap\n");
    fx.main_db
        .insert_local_repository(
            svod.to_str().unwrap(),
            "swan_practices",
            Some(codex.id),
            Some("server"),
        )
        .unwrap();
    fx.main_db.connect_codex(fx.project_id, codex.id).unwrap();
    "docs/codex/Swan Practise/rules/no-unwrap.md".to_string()
}

/// T-000247, the reporter's case end to end: a shared repo whose project is
/// connected to a codex publishes its `docs/codex/<name>/` mirror on dev while
/// `share_specs` is on — the helper receives it through the branch (it cannot
/// be mirrored locally: the helper's database knows no codex). A stray file
/// the owner left at the inbox root is swept before the publish and never
/// reaches the remote, and the helper's own syncs never delete the delivered
/// mirror — with no codex connection of its own, the sweep resolves no set
/// and refuses to act.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn t000247_the_codex_mirror_reaches_the_helper_under_share_specs() {
    let w = World::new();
    let fx = &w.fx;
    let mirror = connect_svod(fx);
    // What d_lemma_admin looked like: junk next to the mirror at the root.
    write(&fx.main_dir, "docs/codex/release-log.txt", "junk\n");

    w.join();

    // The mirror landed and the stray is gone from the owner's tree...
    assert!(fx.main_dir.join(&mirror).is_file());
    assert!(!fx.main_dir.join("docs/codex/release-log.txt").exists());
    // ...it is on dev and on the helper's checkout, the stray nowhere.
    assert_eq!(
        fx.remote_file("dev", &mirror).as_deref(),
        Some("do not unwrap\n")
    );
    assert!(fx
        .remote_file("dev", "docs/codex/release-log.txt")
        .is_none());
    assert!(fx.remote_file("helper-dev", &mirror).is_some());
    assert_eq!(w.helper_file(&mirror), "do not unwrap\n");
    // The managed .gitignore of both installs dropped the codex line.
    for text in [w.owner_file(".gitignore"), w.helper_file(".gitignore")] {
        assert!(
            !text.lines().any(|l| l.trim() == "docs/codex/"),
            "the shared render must drop the codex ignore:\n{}",
            text
        );
    }
    // The helper never sweeps what it received: another sync of its own leaves
    // the mirror alone and its commits never carry codex deletions.
    w.sync_helper();
    assert!(fx.helper_dir.join(&mirror).is_file());
    assert!(g(
        &fx.helper_dir,
        &["status", "--porcelain", "--", "docs/codex/"]
    )
    .trim()
    .is_empty());
}

/// T-000247 with the flag off: `share_specs` stored OFF before sharing is
/// enabled keeps `docs/codex/` ignored on both installs — the owner still
/// mirrors the svod locally (the broadcast does not consult the flag) but
/// nothing under the folder is ever committed or reaches the helper.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn t000247_with_specs_off_the_mirror_stays_local() {
    let w = World::new();
    let fx = &w.fx;
    let mirror = connect_svod(fx);
    // The owner's choice before the first sync that could commit the mirror.
    set_repo_share_specs(&fx.main_db, fx.main_repo, false).unwrap();

    w.join();

    // The local mirror exists (the broadcast ran) but stayed ignored.
    assert!(fx.main_dir.join(&mirror).is_file());
    let v = ignored(&fx.main_dir, &mirror).expect("docs/codex/ must stay ignored");
    assert!(v.contains("docs/codex/"), "{}", v);
    // Nothing under the folder on any transport branch or the helper's tree.
    for rev in ["dev", "helper-dev"] {
        assert!(
            fx.remote_file(rev, &mirror).is_none(),
            "codex reached {}",
            rev
        );
    }
    assert!(!fx.helper_dir.join("docs/codex").exists());
    // Never tracked on the owner's clone either.
    assert!(g(&fx.main_dir, &["ls-files", "--", "docs/codex/"])
        .trim()
        .is_empty());
}

/// T-000247, the on→off transition: after the mirror already travelled, opting
/// out restores the managed ignore line and stops new codex content — the
/// published commit and its blobs stay on dev (off never untracks history),
/// while the next svod revision stays local.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn t000247_turning_specs_off_afterwards_stops_new_codex_content() {
    let w = World::new();
    let fx = &w.fx;
    let mirror = connect_svod(fx);

    w.join();
    assert_eq!(
        fx.remote_file("dev", &mirror).as_deref(),
        Some("do not unwrap\n")
    );

    // The owner flips the flag; the next svod revision must not travel.
    set_repo_share_specs(&fx.main_db, fx.main_repo, false).unwrap();
    write(
        &fx._tmp.path().join("svod"),
        "practices/rules/r2.md",
        "rule two\n",
    );
    w.sync_owner();
    w.sync_helper();
    w.sync_owner();

    // The ignore is back on both installs, the published mirror still on dev.
    for text in [w.owner_file(".gitignore"), w.helper_file(".gitignore")] {
        assert!(
            text.lines().any(|l| l.trim() == "docs/codex/"),
            "off must restore the codex ignore:\n{}",
            text
        );
    }
    assert_eq!(
        fx.remote_file("dev", &mirror).as_deref(),
        Some("do not unwrap\n")
    );
    // The new rule stayed local: not on dev, not on the helper's checkout.
    let r2 = "docs/codex/Swan Practise/rules/r2.md";
    assert!(fx.main_dir.join(r2).is_file());
    assert!(fx.remote_file("dev", r2).is_none());
    assert!(!fx.helper_dir.join(r2).exists());
}

/// T-000256: a current branch that also holds the user's own unpushed
/// commits is never pushed — the shared state still goes out, as a sync
/// commit built on the remote tip (LenSA's `2d6ac92`: the helper worked on
/// `dev`, a sync commit landed on top of their code, and the push carried
/// it to origin before the local test run ended).
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_current_branch_with_foreign_commits_publishes_shared_only() {
    let w = World::new();
    let fx = &w.fx;
    w.participants();

    // The helper works on `dev` directly: a code commit, then a task row.
    g(&fx.helper_dir, &["checkout", "-q", "dev"]);
    write(&fx.helper_dir, "src.rs", "fn main() {}\n");
    g(&fx.helper_dir, &["add", "src.rs"]);
    g(&fx.helper_dir, &["commit", "-q", "-m", "code"]);
    let foreign = g(&fx.helper_dir, &["rev-parse", "HEAD"]);
    append(
        &fx.helper_dir,
        "docs/todo.md",
        &task_line("T-500001", "later task", "open"),
    );
    let old_dev = fx.remote_rev("dev").unwrap();

    w.sync_helper();

    let new_dev = fx.remote_rev("dev").unwrap();
    assert_ne!(new_dev, old_dev, "the shared change went out");
    assert_eq!(
        g(&fx.origin, &["rev-parse", "dev^"]),
        old_dev,
        "the published commit was built on the remote tip"
    );
    assert_eq!(
        g(&fx.origin, &["log", "-1", "--format=%s", "dev"]),
        "chore(sdh-sync): sync shared files"
    );
    let todo = fx.remote_file("dev", "docs/todo.md").unwrap();
    assert!(todo.contains("T-500001"), "{}", todo);
    assert_eq!(fx.remote_file("dev", "src.rs"), None);
    // The foreign commit object never even reached origin.
    assert!(!Command::new("git")
        .args(["cat-file", "-e", &foreign])
        .current_dir(&fx.origin)
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success());
    // The local branch keeps everything: clean tree, user's work unpushed.
    assert!(g(&fx.helper_dir, &["status", "--porcelain"])
        .trim()
        .is_empty());
    assert_eq!(fx.helper_status(), None);

    // The next sync merges the remote commit back in; the shared paths are
    // already equal, so nothing new is published.
    w.sync_helper();
    assert_eq!(fx.remote_rev("dev").unwrap(), new_dev);
    assert!(g(&fx.helper_dir, &["status", "--porcelain"])
        .trim()
        .is_empty());
}
