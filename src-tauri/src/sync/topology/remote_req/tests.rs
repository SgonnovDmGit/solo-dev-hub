use super::*;
use crate::{
    git_sync,
    sync::{
        self,
        topology::{
            self,
            privacy::{Account, RepoFact},
        },
    },
};
use std::{
    fs,
    path::{Path, PathBuf},
};
use sync_pass::{before_effect, Boundary};

const SERVER: &str = "parentowner/parent-repo";
const MICROSERVICE: &str = "msowner/ms-repo";

fn git() -> GitBinary {
    GitBinary::new(PathBuf::from("git"))
}

fn list(db: &AppDb, project: i64) -> Result<Vec<RouteStatus>, String> {
    super::list(db, &git(), project)
}

/// T-000324: whatever `f` transfers, it does under the account the operation
/// started with. An unbound call is refused here exactly as in the app.
fn under_account<T>(db: &AppDb, f: impl FnOnce() -> T) -> (T, Vec<git_sync::github::seam::Call>) {
    let account = rule_proposal_account(db).map(|(login, _)| login);
    let (result, calls) = git_sync::github::seam::record(f);
    for call in &calls {
        assert_eq!(call.login, account, "{call:?}");
    }
    (result, calls)
}

fn run_project(db: &AppDb, git: &GitBinary, project: i64) -> Vec<String> {
    under_account(db, || super::run_project(db, git, project)).0
}

fn confirm(
    db: &AppDb,
    git: &GitBinary,
    project: i64,
    id: &str,
    filename: &str,
    revision: Revision,
) -> Result<(), String> {
    under_account(db, || {
        super::confirm(db, git, project, id, filename, revision)
    })
    .0
}

#[allow(clippy::too_many_arguments)]
fn publish_public(
    db: &AppDb,
    git: &GitBinary,
    project: i64,
    id: &str,
    filename: &str,
    sender: &str,
    revision: Revision,
    review: Option<PublicReview>,
) -> Result<(), String> {
    under_account(db, || {
        super::publish_public(db, git, project, id, filename, sender, revision, review)
    })
    .0
}

fn g(root: &Path, args: &[&str]) -> String {
    String::from_utf8(git_sync::run_ok(&git(), root, args).unwrap().stdout)
        .unwrap()
        .trim()
        .into()
}

struct Remote {
    work: tempfile::TempDir,
    bare: tempfile::TempDir,
}

impl Remote {
    fn new(slug: &str) -> Self {
        let work = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        g(work.path(), &["init", "-b", "dev"]);
        for (k, v) in [
            ("user.name", "Fixture writer"),
            ("user.email", "fixture@example.invalid"),
            ("commit.gpgsign", "false"),
            ("protocol.https.allow", "never"), // GitHub slug is identity only; all fixture transport is local.
        ] {
            g(work.path(), &["config", k, v]);
        }
        g(
            work.path(),
            &["commit", "--allow-empty", "-m", "fixture source"],
        );
        g(bare.path(), &["init", "--bare", "-b", "dev"]);
        g(
            work.path(),
            &["remote", "add", "origin", &git_sync::github_clone_url(slug)],
        );
        topology::TEST_ORIGINS.with(|origins| {
            origins
                .borrow_mut()
                .insert(slug.into(), bare.path().to_str().unwrap().into());
        });
        Self { work, bare }
    }
    fn push_dev(&self) {
        g(
            self.work.path(),
            &[
                "push",
                self.bare.path().to_str().unwrap(),
                "HEAD:refs/heads/dev",
            ],
        );
    }
}

pub(super) fn add(db: &AppDb, project: i64, slug: &str, id: i64, checkout: Option<&Path>) -> i64 {
    let repo = db
        .force_insert_github_repo(slug, None, None, None, None, Some(id))
        .unwrap();
    let id = db.bump_repo_id(repo.id);
    db.assign_repository(id, Some(project), Some("server"))
        .unwrap();
    if let Some(checkout) = checkout {
        db.set_repo_local_path(id, checkout.to_str()).unwrap();
    }
    id
}

fn facts(login: &str, visibility: Visibility) -> Evidence {
    Evidence {
        account: Some(Account {
            login: login.into(),
            id: if login == "parentowner" { 110 } else { 210 },
        }),
        repos: [(SERVER, 11, "parentowner"), (MICROSERVICE, 21, "msowner")]
            .into_iter()
            .map(|(name, id, owner)| RepoFact {
                full_name: name.into(),
                github_id: id,
                can_administer: login == owner,
                visibility,
            })
            .collect(),
        approve_private_anchor: false,
    }
}

fn fresh(db: &AppDb, visibility: Visibility) {
    let login = db.github_login().unwrap();
    for request in topology::evidence_requests(db) {
        assert!(topology::accept_evidence(
            db,
            request.request_id,
            facts(&login, visibility)
        ));
    }
}

fn pass(db: &AppDb, project: i64) {
    db.remote_req.0.lock().unwrap().clear();
    fresh(db, Visibility::Private);
    let result = sync::project_sync::run_project_sync_in(db, project, None).unwrap();
    let issues: Vec<_> = result
        .errors
        .into_iter()
        .filter(|e| e.subject == "Remote REQ")
        .collect();
    assert!(issues.is_empty(), "{issues:?}");
}

struct ExchangeFixture {
    a: Remote,
    b: Remote,
    _db_dir: tempfile::TempDir,
    parent_file: PathBuf,
    parent: AppDb,
    ms: AppDb,
    p: i64,
    m: i64,
    remote_project: i64,
    a_id: i64,
    peer: i64,
    base: [String; 2],
    ms_link: String,
}

fn exchange_fixture() -> ExchangeFixture {
    exchange_fixture_with_visibility(Visibility::Private)
}

fn exchange_fixture_with_visibility(visibility: Visibility) -> ExchangeFixture {
    let public = visibility == Visibility::Public;
    let a = Remote::new(SERVER);
    let b = Remote::new(MICROSERVICE);
    let db_dir = tempfile::tempdir().unwrap();
    let parent_file = db_dir.path().join("parent.sqlite");
    let ms_file = db_dir.path().join("ms.sqlite");
    let parent = AppDb::new(parent_file.clone()).unwrap();
    let ms = AppDb::new(ms_file.clone()).unwrap();
    parent.set_setting("github_login", "parentowner").unwrap();
    ms.set_setting("github_login", "msowner").unwrap();
    let p = parent
        .create_project("Parent", None, "standard")
        .unwrap()
        .id;
    let m = parent
        .create_project("Mailer", None, "microservice")
        .unwrap()
        .id;
    let remote_project = ms
        .create_project("Mailer (independent)", None, "microservice")
        .unwrap()
        .id;
    let a_id = add(&parent, p, SERVER, 11, Some(a.work.path()));
    let peer = add(&parent, m, MICROSERVICE, 21, None);
    let b_id = add(&ms, remote_project, MICROSERVICE, 21, Some(b.work.path()));
    parent.connect_microservice(p, m).unwrap();
    parent.set_autocommit_branch(a_id, Some("dev")).unwrap();
    parent.set_shared_mode(a_id, true).unwrap();
    parent.set_shared_role(a_id, Some("main")).unwrap();
    let structure = topology::enrollment_only(
        topology::ss::build_structure(&parent, a_id, "parentowner", None).unwrap(),
        None,
        SERVER,
    );
    fs::create_dir(a.work.path().join(".sdh")).unwrap();
    fs::write(
        a.work.path().join(topology::ss::STRUCTURE_REL_PATH),
        topology::ss::serialize_structure(&structure),
    )
    .unwrap();
    g(a.work.path(), &["add", ".sdh"]);
    g(a.work.path(), &["commit", "-m", "fixture enrollment only"]);
    a.push_dev();
    b.push_dev();
    g(a.work.path(), &["remote", "add", "fixture-writer", a.bare.path().to_str().unwrap()]);
    let tip = g(a.bare.path(), &["rev-parse", "dev"]);
    let maintain = |parent: &AppDb| {
        topology::maintain_owner(
            parent,
            &git(),
            &parent.get_repository(a_id).unwrap(),
            a.work.path(),
            "parentowner",
            "dev",
            &tip,
            |changes| {
                let next = git_sync::commit_files_onto_rev(
                    &git(),
                    a.work.path(),
                    &tip,
                    changes,
                    "fixture automatic topology publication",
                    "Fixture writer",
                    "fixture@example.invalid",
                )?
                .ok_or("expected a detached topology commit")?;
                let pushed = git_sync::push_refs_checked(
                    &git(),
                    a.work.path(),
                    "fixture-writer",
                    &[(&next, "dev", Some(&tip))],
                )
                .map_err(|err| err.to_string())?;
                if pushed != vec![("dev".into(), git_sync::PushOutcome::Pushed)] {
                    return Err("expected a checked advance of the fixture anchor".into());
                }
                Ok(())
            },
        )
    };
    let waiting = |db: &AppDb, status| {
        assert!(!maintain(db).unwrap());
        assert_eq!(
            topology::publication_status(db, Some(a_id), None),
            Some(status)
        );
    };
    waiting(&parent, topology::PublicationStatus::Checking);
    let [probe]: [topology::EvidenceRequest; 1] =
        topology::evidence_requests(&parent).try_into().unwrap();
    assert_eq!(
        topology::accept_evidence(&parent, probe.request_id, facts("parentowner", visibility)),
        public
    );
    let parent = if public {
        parent
    } else {
        waiting(&parent, topology::PublicationStatus::ApprovalRequired);
        assert_eq!(g(a.bare.path(), &["rev-parse", "dev"]), tip);
        let [review]: [topology::EvidenceRequest; 1] =
            topology::evidence_requests(&parent).try_into().unwrap();
        assert!(review.private_anchor_review.is_some());
        let mut consent = facts("parentowner", visibility);
        consent.approve_private_anchor = true;
        assert!(topology::accept_evidence(
            &parent,
            review.request_id,
            consent
        ));
        // Restart before publication: durable consent still needs fresh evidence.
        drop(parent);
        let parent = AppDb::new(parent_file.clone()).unwrap();
        waiting(&parent, topology::PublicationStatus::Checking);
        fresh(&parent, visibility);
        parent
    };
    assert!(
        maintain(&parent).unwrap(),
        "the real maintainer must publish the graph before issuing"
    );
    // The remainder isolates exchange writes: do not run unrelated shared
    // maintenance that could advance the source ref during project sync.
    parent.set_shared_mode(a_id, false).unwrap();
    let base = [
        g(a.bare.path(), &["rev-parse", "dev"]),
        g(b.bare.path(), &["rev-parse", "dev"]),
    ];
    assert!(prepare(
        &parent,
        &git(),
        Registration {
            project_id: p,
            microservice_project_id: Some(m),
            link: Some("https://evil.invalid".into())
        }
    )
    .is_err());
    let issue = prepare(
        &parent,
        &git(),
        Registration {
            project_id: p,
            microservice_project_id: Some(m),
            link: None,
        },
    )
    .unwrap();
    fresh(&parent, visibility);
    if public {
        assert!(approve(&parent, &git(), issue.request_id, false).is_err());
    }
    let link = approve(&parent, &git(), issue.request_id, public)
        .unwrap()
        .unwrap();
    let review = prepare(
        &ms,
        &git(),
        Registration {
            project_id: remote_project,
            microservice_project_id: None,
            link: Some(link.clone()),
        },
    )
    .unwrap();
    let ms_link_source = link;
    let mut missing = facts("msowner", visibility);
    missing.repos.remove(0);
    assert!(topology::accept_evidence(&ms, review.request_id, missing));
    assert!(approve(&ms, &git(), review.request_id, public).is_err());
    let review = prepare(
        &ms,
        &git(),
        Registration {
            project_id: remote_project,
            microservice_project_id: None,
            link: Some(ms_link_source.clone()),
        },
    )
    .unwrap();
    let saved_link = ms_link_source.clone();
    fresh(&ms, visibility);
    assert!(approve(&ms, &git(), review.request_id, public)
        .unwrap()
        .is_none());
    let ms_link = saved_link;
    assert!(!ms.get_shared_state(b_id).unwrap().shared_mode);
    assert!(ms.get_repository_by_name(SERVER).is_err());
    assert!(assigned(
        &parent,
        &parent.get_repository(a_id).unwrap(),
        &parent.get_repository(peer).unwrap()
    ));
    ExchangeFixture {
        a,
        b,
        _db_dir: db_dir,
        parent_file,
        parent,
        ms,
        p,
        m,
        remote_project,
        a_id,
        peer,
        base,
        ms_link,
    }
}

fn cleanup_pass(db: &AppDb, project: i64, facts: &Evidence) -> Vec<String> {
    db.remote_req.0.lock().unwrap().clear();
    for request in requests(db) {
        assert!(submit(db, request.request_id, facts));
    }
    let issues = run_project(db, &git(), project);
    if !issues.is_empty() {
        eprintln!("{:?}: {issues:#?}", db.github_login());
    }
    issues
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
fn remote_req_exchange_transfers_under_the_sdh_account() {
    let fx = exchange_fixture();
    let (db, git) = (&fx.parent, git());
    let route = list(db, fx.p).unwrap().remove(0);
    fs::write(
        fx.a.work.path().join(&route.outbox).join("REQ-001_a.md"),
        "body",
    )
    .unwrap();
    let run = || {
        db.remote_req.0.lock().unwrap().clear();
        fresh(db, Visibility::Private);
        let (issues, calls) = under_account(db, || super::run_project(db, &git, fx.p));
        assert!(issues.is_empty(), "{issues:?}");
        for call in &calls {
            assert_eq!(call.login.as_deref(), Some("parentowner"));
            assert_eq!(call.binding, Some((fx.a_id, SERVER.into())), "{call:?}");
        }
        calls.into_iter().map(|c| c.operation).collect::<Vec<_>>()
    };
    let active = run();
    assert!(active.contains(&"fetch".into()) && active.contains(&"push".into()));
    set_revoked(db, fx.p, &route.id).unwrap();
    let revoked = run();
    assert!(revoked.contains(&"fetch".into()) && revoked.contains(&"push".into()));
    assert_eq!(list(db, fx.p).unwrap()[0].status, "revoked");
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn shared_confirmation_closes_without_removing_a_previous_generation_marker() {
    let ExchangeFixture {
        a,
        b: _b,
        _db_dir,
        parent,
        ms,
        p,
        m,
        remote_project,
        a_id,
        ..
    } = exchange_fixture();
    let _writer = sync::shared::fixture_writer_version_guard("1.25.3");
    let git = git();
    let root = a.work.path();
    let local_origin = a.bare.path().to_string_lossy().replace('\\', "/");
    g(
        root,
        &[
            "config",
            &format!("url.{local_origin}.insteadOf"),
            &git_sync::github_clone_url(SERVER),
        ],
    );
    let update = || {
        g(root, &["fetch", "origin"]);
        g(root, &["merge", "--ff-only", "origin/dev"]);
    };
    update();
    let attrs = include_str!("../../../../templates/_global/.gitattributes.tmpl");
    parent
        .upsert_template_file("_global", ".gitattributes.tmpl", attrs, false)
        .unwrap();
    sync::gitattributes::sync_gitattributes_section(
        &sync::shared::gitattributes_template_for(attrs, true),
        root,
    )
    .unwrap();
    sync::shared::test_support::write(
        root,
        ".sdh/app-versions/parentowner.json",
        r#"{"app_version":"1.25.3"}"#,
    );
    g(root, &["add", "-f", ".sdh", ".gitattributes"]);
    g(root, &["commit", "-m", "fixture declares compatible owner"]);
    g(root, &["push", "origin", "dev"]);
    parent.set_shared_mode(a_id, true).unwrap();
    for _ in 0..7 {
        sync::shared::maintain_chronology(&parent, &git, a_id);
        update();
        if fs::read_to_string(root.join(".sdh/protocol.json"))
            .is_ok_and(|protocol| protocol.contains(r#""chronology": 3"#))
        {
            break;
        }
    }
    let protocol = fs::read_to_string(root.join(".sdh/protocol.json"));
    assert!(
        protocol.as_ref().is_ok_and(|s| s.contains(r#""chronology": 3"#)),
        "{protocol:?}; {:?}",
        sync::shared::maintenance_status(&parent, a_id).detail,
    );

    let owner_pass = || {
        update();
        let issues = cleanup_pass(&parent, p, &facts("parentowner", Visibility::Private));
        assert!(issues.is_empty(), "{issues:?}");
    };
    let recipient_pass = || {
        let issues = cleanup_pass(&ms, remote_project, &facts("msowner", Visibility::Private));
        assert!(issues.is_empty(), "{issues:?}");
    };
    let route = list(&parent, p).unwrap().remove(0);
    let name = "REQ-042_confirmation.md";
    let body_path = format!("{}/{name}", route.outbox);
    let marker_path = format!("{}/REQ-042_confirmation.impl.md", route.outbox);
    let key = route.outbox.rsplit('/').next().unwrap();
    let control_path = format!(".sdh/remote-req/{key}.json");
    let body = "request approved for the new generation\n";
    let revision = Revision::of(body.as_bytes());
    let marker = format!("{}\n", sync_pass::marker_line(revision.clone()));
    let marker_bytes = || {
        git_sync::run_ok(
            &git,
            a.bare.path(),
            &["show", &format!("dev:{marker_path}")],
        )
        .unwrap()
        .stdout
    };
    owner_pass();
    recipient_pass();
    owner_pass();
    sync::shared::test_support::write(root, &marker_path, &marker);
    owner_pass();
    assert_eq!(marker_bytes(), marker.as_bytes());

    set_revoked(&parent, p, &route.id).unwrap();
    owner_pass();
    assert_eq!(list(&parent, p).unwrap()[0].status, "revoked");
    // A fresh registration can see the existing owner ref without having
    // the previous installation's route row to mark as locally renewed.
    parent
        .conn
        .lock()
        .unwrap()
        .execute("DELETE FROM settings WHERE key = ?1", [&route.id])
        .unwrap();
    let review = prepare(
        &parent,
        &git,
        Registration {
            project_id: p,
            microservice_project_id: Some(m),
            link: None,
        },
    )
    .unwrap();
    fresh(&parent, Visibility::Private);
    approve(&parent, &git, review.request_id, false).unwrap();
    let installed = row_with(&parent.conn.lock().unwrap(), &route.id)
        .unwrap()
        .unwrap()
        .installed;
    assert!(!installed.renewed_private);
    owner_pass();
    recipient_pass();
    owner_pass();
    let descriptor: serde_json::Value = serde_json::from_str(&g(
        a.bare.path(),
        &["show", &format!("dev:{control_path}")],
    ))
    .unwrap();
    assert_eq!(descriptor["renewed"], true);
    assert_eq!(
        descriptor["consent"],
        installed.consent_generation.to_string()
    );
    owner_pass();
    sync::shared::test_support::write(root, &body_path, body);
    let req = ReqName::new(name).unwrap();
    let read_row = || {
        row_with(&parent.conn.lock().unwrap(), &route.id)
            .unwrap()
            .unwrap()
    };
    for _ in 0..4 {
        owner_pass();
        if read_row().installed.documents[0]
            .get(&req)
            .is_some_and(|doc| doc.observed.as_ref() == Some(&revision))
        {
            break;
        }
    }
    update();
    confirm(&parent, &git, p, &route.id, name, revision.clone()).unwrap();
    for _ in 0..4 {
        owner_pass();
        if read_row().installed.documents[0]
            .get(&req)
            .is_some_and(|doc| doc.close.is_none())
        {
            break;
        }
    }
    let row = read_row();
    assert!(row.installed.documents[0][&req].close.is_none());
    let path = format!("{}:docs/InOutBox/req-exchange/{key}/binding.json", exchange_ref());
    let manifest = g(a.bare.path(), &["show", &path]);
    let manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    let sent = manifest["state"]["requests"].as_array().unwrap().iter()
        .find(|sent| sent["name"] == name).unwrap();
    assert!(sent["active"].is_null());
    assert!(sent["retired"].as_array().unwrap().iter().any(|entry|
        entry["body"] == serde_json::json!(revision)
            && entry["closed_via"] == "sender_confirmation"
    ));
    assert!(g(a.bare.path(), &["ls-tree", "dev", "--", &body_path]).is_empty());
    assert_eq!(marker_bytes(), marker.as_bytes());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn revoke_cleanup_audience_drift_then_explicit_reapproval() {
    let ExchangeFixture { a, b, parent, ms, p, m, remote_project, base, ms_link, .. } = exchange_fixture();
    let local = list(&parent, p).unwrap().remove(0);
    let outbox = a.work.path().join(&local.outbox);
    let private = "private body already on the old writer ref";
    fs::write(outbox.join("REQ-drift.md"), private).unwrap();
    let private_parent = facts("parentowner", Visibility::Private);
    let private_ms = facts("msowner", Visibility::Private);
    assert!(cleanup_pass(&parent, p, &private_parent).is_empty());
    assert!(cleanup_pass(&ms, remote_project, &private_ms).is_empty());
    assert!(cleanup_pass(&parent, p, &private_parent).is_empty());
    let branches = |bare: &Path| g(bare, &["for-each-ref", "--format=%(refname) %(objectname)"]);
    let before = rows(&parent).unwrap().remove(0).installed;
    let lane = |i: usize| {
        format!("docs/InOutBox/req-exchange/{}", before.approvals[i].binding().key().unwrap())
    };
    let body = format!("{}:{}", exchange_ref(), lane(0) + "/REQ-drift.md");
    assert_eq!(g(a.bare.path(), &["show", &body]), private);
    // Seed direction-true traffic before the revocation: the microservice
    // sends a reverse request and the parent publishes its response, so the
    // withdrawal scrub is checked against a recipient lane that actually
    // carries response Markdown instead of an empty one.
    let ms_local = list(&ms, remote_project).unwrap().remove(0);
    let ms_outbox = b.work.path().join(&ms_local.outbox);
    fs::write(ms_outbox.join("REQ-reverse.md"), "reverse body").unwrap();
    let parent_inbox = a.work.path().join(&local.inbox);
    for (db, project, fact) in [
        (&ms, remote_project, &private_ms),
        (&parent, p, &private_parent),
        (&ms, remote_project, &private_ms),
        (&parent, p, &private_parent),
    ] {
        assert!(cleanup_pass(db, project, fact).is_empty());
    }
    assert_eq!(
        fs::read_to_string(parent_inbox.join("REQ-reverse.md")).unwrap(),
        "reverse body"
    );
    fs::write(parent_inbox.join("REQ-reverse.response.md"), "parent response").unwrap();
    for (db, project, fact) in [
        (&parent, p, &private_parent),
        (&ms, remote_project, &private_ms),
        (&parent, p, &private_parent),
    ] {
        assert!(cleanup_pass(db, project, fact).is_empty());
    }
    let resp = format!("{}:{}", exchange_ref(), lane(1) + "/REQ-reverse.response.md");
    assert_eq!(g(a.bare.path(), &["show", &resp]), "parent response");
    // The seeded traffic advanced the continuity checkpoints: the
    // carry-forward assertions below compare against the state right
    // before the revocation, not the pre-seeding snapshot.
    let before = rows(&parent).unwrap().remove(0).installed;
    let before_peer = branches(b.bare.path());
    // Capture the exact wire-level consent identifiers before revocation:
    // they are approval-level UUIDs, not the route's consent generation, so
    // only the wire itself can tell them apart afterwards.
    let wire_consent = |lane: &str, field: &str| {
        let text = g(a.bare.path(), &["show", &format!("{}:{}/binding.json", exchange_ref(), lane)]);
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["state"][field]["consent"]
            .as_str().unwrap().to_owned()
    };
    let pre_offer_consent = wire_consent(&lane(0), "offer");
    let pre_ack_consent = wire_consent(&lane(1), "acknowledgement");
    let ms_wire_consent = |lane: &str, field: &str| {
        let text = g(b.bare.path(), &["show", &format!("{}:{}/binding.json", exchange_ref(), lane)]);
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["state"][field]["consent"]
            .as_str().unwrap().to_owned()
    };
    let pre_ms_ack_consent = ms_wire_consent(&lane(0), "acknowledgement");
    let old_ref = g(a.bare.path(), &["rev-parse", exchange_ref()]);
    let mut drift = private_parent.clone();
    drift.repos[0].visibility = Visibility::Public;
    let active_errors = cleanup_pass(&parent, p, &drift);
    assert!(!active_errors.is_empty());
    assert_eq!(g(a.bare.path(), &["rev-parse", exchange_ref()]), old_ref);

    set_revoked(&parent, p, &local.id).unwrap();
    drift.repos.truncate(1); // only the same writer is verifiable
    let errors = cleanup_pass(&parent, p, &drift);
    assert!(errors.is_empty(), "{errors:?}");
    let revoked = rows(&parent).unwrap().remove(0).installed;
    assert_eq!(revoked.status, "revoked");
    assert_ne!(revoked.consent_generation, before.consent_generation);
    assert_eq!(revoked.refs[0][1], before.refs[0][1]);
    assert_eq!(revoked.refs[1][1], before.refs[1][1]);
    assert!(revoked.documents[0].contains_key(&ReqName::new("REQ-drift.md").unwrap()));
    // Withdrawal retires the published content but keeps the tombstone
    // manifests as the protocol evidence; it does not depend on the peer.
    let tree = g(a.bare.path(), &["ls-tree", "-r", "--name-only", exchange_ref()]);
    let remaining: Vec<&str> = tree.lines().collect();
    assert_eq!(remaining.len(), 2, "{tree}");
    assert!(remaining.iter().all(|path| {
        [lane(0), lane(1)].iter().any(|prefix| *path == format!("{prefix}/binding.json"))
    }), "{tree}");
    let offer = g(a.bare.path(), &["show", &format!("{}:{}/binding.json", exchange_ref(), lane(0))]);
    let offer: serde_json::Value = serde_json::from_str(&offer).unwrap();
    let retired_consents = offer["state"]["revoked_consents"].as_array().unwrap();
    assert!(
        retired_consents.iter().any(|c| c.as_str() == Some(pre_offer_consent.as_str())),
        "the pre-revocation offer consent must be retired on the sender lane: {offer}"
    );
    assert_eq!(offer["state"]["offer"]["consent"].as_str(), Some(pre_offer_consent.as_str()));
    let ack = g(a.bare.path(), &["show", &format!("{}:{}/binding.json", exchange_ref(), lane(1))]);
    let ack: serde_json::Value = serde_json::from_str(&ack).unwrap();
    assert_eq!(ack["state"]["requests"], serde_json::json!([]));
    let ack_retired = ack["state"]["revoked_consents"].as_array().unwrap();
    assert!(
        ack_retired.iter().any(|c| c.as_str() == Some(pre_ack_consent.as_str())),
        "the pre-revocation ack consent must be retired on the recipient lane: {ack}"
    );
    // The seeded recipient response is scrubbed with the retirement: no
    // response Markdown stays served at the ref tip.
    assert!(git_sync::run_ok(&git(), a.bare.path(), &["show", &resp]).is_err());
    let removal = g(a.bare.path(), &["diff", "--name-status", old_ref.as_str(), exchange_ref()]);
    assert!(removal.lines().any(|line| line == format!("D	{}/REQ-drift.md", lane(0))), "{removal}");
    assert!(removal.lines().all(|line| {
        line.strip_prefix("M	").or_else(|| line.strip_prefix("D	"))
            .is_some_and(|path| [lane(0), lane(1)].iter().any(|prefix| path.starts_with(&format!("{prefix}/"))))
    }), "{removal}");
    assert_eq!(g(a.bare.path(), &["show", &body.replace(exchange_ref(), &old_ref)]), private);
    assert_eq!(fs::read_to_string(outbox.join("REQ-drift.md")).unwrap(), private);
    assert_eq!(branches(b.bare.path()), before_peer);
    assert_eq!(g(a.bare.path(), &["rev-parse", "dev"]), base[0]);

    let review = prepare(&parent, &git(), Registration {
        project_id: p, microservice_project_id: Some(m), link: None,
    }).unwrap();
    let all_public = facts("parentowner", Visibility::Public);
    assert!(submit(&parent, review.request_id, &all_public));
    assert!(approve(&parent, &git(), review.request_id, false).is_err());
    approve(&parent, &git(), review.request_id, true).unwrap();
    let renewed = rows(&parent).unwrap().remove(0).installed;
    assert_ne!(renewed.consent_generation, revoked.consent_generation);
    assert_eq!(renewed.refs, revoked.refs);
    assert!(renewed.public_documents.iter().all(BTreeMap::is_empty));
    let issues = cleanup_pass(&parent, p, &all_public);
    assert!(issues.iter().all(|issue| issue.contains("explicit approval")), "{issues:?}");
    assert!(git_sync::run_ok(&git(), a.bare.path(), &["show", &body]).is_err());
    assert_eq!(branches(b.bare.path()), before_peer);

    // The renewal crosses exactly the reviewed tombstone generation: the
    // sender offer is active again...
    let reoffered = g(a.bare.path(), &["show", &format!("{}:{}/binding.json", exchange_ref(), lane(0))]);
    let reoffered: serde_json::Value = serde_json::from_str(&reoffered).unwrap();
    let live_consent = reoffered["state"]["offer"]["consent"].as_str().unwrap();
    let retired_after: Vec<&str> = reoffered["state"]["revoked_consents"]
        .as_array().unwrap().iter().filter_map(|c| c.as_str()).collect();
    assert!(
        !retired_after.contains(&live_consent),
        "the re-armed offer consent must be live, not retired: {reoffered}"
    );
    assert_ne!(live_consent, pre_offer_consent, "renewal must allocate a fresh sender consent");
    // The scrubbed response is now bare on the wire, so the local copy is
    // queued content under the new public scope and would need its own
    // exact-bytes approval. The operator choice here is not to re-publish
    // the draft at all: it was already delivered before the revocation.
    fs::remove_file(parent_inbox.join("REQ-reverse.response.md")).unwrap();
    // Both installations now see the same public visibility map. The
    // privately enrolled recipient installation must hold at audience
    // drift: its recorded audiences no longer match the evidence, and no
    // delivery may resume on the pre-change acknowledgement.
    let ms_public = facts("msowner", Visibility::Public);
    let issues = cleanup_pass(&ms, remote_project, &ms_public);
    assert!(
        issues.iter().any(|issue| issue.contains("audience")),
        "the recipient must hold at audience drift, got: {issues:?}"
    );
    // While the recipient is still holding, the sender queues and explicitly
    // approves the exact public bytes of a new revision. The pre-renewal
    // private acknowledgement must not satisfy the renewed public offer:
    // pumping both sides leaves the revision off the wire and out of the
    // recipient inbox — publication waits for the recipient's own renewal.
    fs::write(outbox.join("REQ-drift.md"), "renewed public revision").unwrap();
    let _ = cleanup_pass(&parent, p, &all_public);
    let routes = list(&parent, p).unwrap();
    let (route_row, draft) = routes
        .iter()
        .filter_map(|r| {
            r.requests
                .iter()
                .find(|req| req.filename == "REQ-drift.md" && req.public_candidate.is_some())
                .map(|req| (r, req))
        })
        .next()
        .expect("pending public draft for the renewed revision");
    publish_public(
        &parent,
        &git(),
        p,
        &route_row.id,
        "REQ-drift.md",
        SERVER,
        draft.public_candidate.clone().unwrap(),
        draft.public_review.clone(),
    )
    .unwrap();
    for (db, project, fact) in [
        (&parent, p, &all_public),
        (&ms, remote_project, &ms_public),
        (&parent, p, &all_public),
    ] {
        let _ = cleanup_pass(db, project, fact);
    }
    assert!(
        git_sync::run_ok(&git(), a.bare.path(), &["show", &body]).is_err(),
        "the approved revision must stay off the wire while the recipient holds"
    );
    assert!(
        !b.work.path().join(&ms_local.inbox).join("REQ-drift.md").exists()
            || fs::read_to_string(b.work.path().join(&ms_local.inbox).join("REQ-drift.md")).unwrap() != "renewed public revision",
        "the approved revision must not reach the holding recipient"
    );
    // The recipient renews consent explicitly: revoke, publish the
    // withdrawal, then re-approve under the now-public audience.
    let ms_route = rows(&ms).unwrap().remove(0).installed;
    set_revoked(&ms, remote_project, &ms_route.key().unwrap()).unwrap();
    for _ in 0..12 {
        let _ = cleanup_pass(&ms, remote_project, &ms_public);
        let _ = cleanup_pass(&parent, p, &all_public);
        if rows(&ms).unwrap()[0].installed.status == "revoked" {
            break;
        }
    }
    assert_eq!(rows(&ms).unwrap()[0].installed.status, "revoked");
    let review = prepare(&ms, &git(), Registration {
        project_id: remote_project, microservice_project_id: None, link: Some(ms_link),
    }).unwrap();
    assert!(submit(&ms, review.request_id, &ms_public));
    approve(&ms, &git(), review.request_id, true).unwrap();
    // With both sides renewed under the same public audience, pumping both
    // completes the handshake; the wire acknowledgement is a NEW live
    // consent, neither the pre-change one nor any retired grant.
    for (db, project, fact) in [
        (&ms, remote_project, &ms_public),
        (&parent, p, &all_public),
        (&ms, remote_project, &ms_public),
    ] {
        let issues = cleanup_pass(db, project, fact);
        assert!(issues.is_empty(), "{issues:?}");
    }
    let reacked = g(b.bare.path(), &["show", &format!("{}:{}/binding.json", exchange_ref(), lane(0))]);
    let reacked: serde_json::Value = serde_json::from_str(&reacked).unwrap();
    let wire_ack = reacked["state"]["acknowledgement"]["consent"].as_str().unwrap();
    let retired = reacked["state"]["revoked_consents"].as_array().unwrap();
    assert!(
        retired.iter().all(|c| c.as_str() != Some(wire_ack)),
        "the wire acknowledgement must be a live consent, not a retired one"
    );
    assert_ne!(
        wire_ack, pre_ms_ack_consent,
        "delivery after the visibility change must use a NEW recipient consent"
    );
    // The revision approved during the hold still carries its exact-bytes
    // approval; once both sides have renewed, pumping delivers it without
    // any further operator action.
    for (db, project, fact) in [
        (&parent, p, &all_public),
        (&ms, remote_project, &ms_public),
        (&parent, p, &all_public),
        (&ms, remote_project, &ms_public),
    ] {
        let issues = cleanup_pass(db, project, fact);
        assert!(issues.is_empty(), "{issues:?}");
    }
    assert_eq!(g(a.bare.path(), &["show", &body]), "renewed public revision");
    assert_eq!(
        fs::read_to_string(b.work.path().join(&ms_local.inbox).join("REQ-drift.md")).unwrap(),
        "renewed public revision"
    );
}


#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn revoke_cleanup_without_the_canonical_edge_or_peer_access() {
    let ExchangeFixture { a, b, parent, p, m, .. } = exchange_fixture();
    let private_parent = facts("parentowner", Visibility::Private);
    assert!(cleanup_pass(&parent, p, &private_parent).is_empty());
    let old_tip = g(a.bare.path(), &["rev-parse", exchange_ref()]);
    let route = rows(&parent).unwrap().remove(0).installed;
    let route_id = route.key().unwrap();
    let anchor_tip = g(a.bare.path(), &["rev-parse", "dev"]);
    let location = format!("{anchor_tip}:{}", topology::PATH);
    let mut payload: topology::Payload =
        serde_json::from_str(&g(a.bare.path(), &["show", &location])).unwrap();
    assert!(!payload.connections.is_empty() && !payload.routes.is_empty());
    payload.connections.clear();
    payload.routes.clear();
    let disconnected = git_sync::commit_files_onto_rev(
        &git(), a.bare.path(), &anchor_tip,
        &[git_sync::FileChange {
            rel_path: topology::PATH.into(),
            content: Some(git_sync::FileContent::Bytes(serde_json::to_vec(&payload).unwrap())),
        }],
        "remove canonical edge", "Fixture writer", "fixture@example.invalid",
    ).unwrap().unwrap();
    g(a.bare.path(), &["update-ref", "refs/heads/dev", &disconnected, &anchor_tip]);
    assert!(registration::canonical(&parent, &git(), &route.link).unwrap_err()
        .contains("no longer acknowledges"));
    parent.disconnect_microservice(p, m).unwrap();
    set_revoked(&parent, p, &route_id).unwrap();
    // T-000327: a withdrawal does not wait for a newer Git either.
    let _old_git = crate::git_ops::fixture_git_version("2.34.1");
    topology::TEST_ORIGINS.with(|origins| {
        origins.borrow_mut().insert(MICROSERVICE.into(), b.bare.path().join("inaccessible").to_str().unwrap().into());
    });
    // The complete evidence still fails on the severed canonical edge on the
    // old code, independent of the separate local-only evidence regression.
    let errors = cleanup_pass(&parent, p, &private_parent);
    assert!(errors.is_empty(), "{errors:?}");
    let revoked = rows(&parent).unwrap().remove(0).installed;
    assert_eq!(revoked.status, "revoked");
    let tip = g(a.bare.path(), &["rev-parse", exchange_ref()]);
    assert_ne!(tip, old_tip);
    let manifest = g(a.bare.path(), &["show", &format!(
        "{tip}:docs/InOutBox/req-exchange/{}/binding.json", route.approvals[0].binding().key().unwrap()
    )]);
    let manifest_v: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    assert_ne!(manifest_v["state"]["revoked_consents"], serde_json::json!([]), "{manifest}");
    assert_eq!(g(a.bare.path(), &["rev-parse", "dev"]), disconnected);
    assert!(git_sync::rev_parse(&git(), b.bare.path(), exchange_ref()).unwrap().is_none());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn isolated_remote_launcher_two_installs() {
    let ExchangeFixture {
        a,
        b,
        _db_dir,
        parent_file,
        parent,
        ms,
        p,
        m: _,
        remote_project,
        a_id,
        peer,
        base,
        ms_link: _,
    } = exchange_fixture();
    let out = a
        .work
        .path()
        .join(list(&parent, p).unwrap()[0].outbox.as_str());
    let inside = b
        .work
        .path()
        .join(list(&ms, remote_project).unwrap()[0].inbox.as_str());
    assert!(
        out.is_dir(),
        "registration should prepare the ignored outbox"
    );
    assert!(crate::git_ops::check_ignore(
        &git(),
        a.work.path(),
        out.strip_prefix(a.work.path()).unwrap(),
        true
    )
    .unwrap());
    let name = "REQ-00001_mail.md";
    let response = "REQ-00001_mail.response.md";
    fs::write(out.join(name), "private first revision").unwrap();
    pass(&parent, p);
    pass(&ms, remote_project);
    // Stop after the final peer read and all push preparation, at the
    // process-spawn boundary. The credential write does not wait for sync.
    let old_tip = g(a.bare.path(), &["rev-parse", exchange_ref()]);
    parent.remote_req.0.lock().unwrap().clear();
    let nonce = requests(&parent)[0].request_id;
    fresh(&parent, Visibility::Private);
    before_effect(Boundary::Push, move |db| {
        change_pat(db, false, || {
            assert!(requests(db).is_empty(), "rotation must not mint requests");
            assert!(!submit(
                db,
                nonce,
                &facts("parentowner", Visibility::Private)
            ));
            Ok(())
        })
        .unwrap();
    });
    let issues = run_project(&parent, &git(), p);
    assert!(
        issues
            .iter()
            .any(|e| e.contains("push not dispatched") && e.contains("credential generation")),
        "{issues:?}"
    );
    assert_eq!(g(a.bare.path(), &["rev-parse", exchange_ref()]), old_tip);
    assert!(!submit(
        &parent,
        nonce,
        &facts("parentowner", Visibility::Private)
    ));
    assert_ne!(requests(&parent)[0].request_id, nonce);
    fresh(&parent, Visibility::Private);
    before_effect(Boundary::AfterPush, |db| {
        change_pat(db, false, || Ok(())).unwrap()
    });
    let issues = run_project(&parent, &git(), p);
    assert!(
        issues
            .iter()
            .any(|e| e.contains("push already dispatched") && e.contains("stale receipt")),
        "{issues:?}"
    );
    assert_ne!(g(a.bare.path(), &["rev-parse", exchange_ref()]), old_tip);
    // This runs after the durable adoption plan and Git/index check, before
    // any file bytes are written. Deletion cannot be bypassed by Git's helper.
    ms.remote_req.0.lock().unwrap().clear();
    fresh(&ms, Visibility::Private);
    before_effect(Boundary::File, |db| {
        change_pat(db, true, || Ok(())).unwrap()
    });
    let issues = run_project(&ms, &git(), remote_project);
    assert!(
        issues.iter().any(|e| e.contains("credential generation")),
        "{issues:?}"
    );
    assert!(!inside.join(name).exists());
    assert!(requests(&ms).is_empty());
    change_pat(&ms, false, || Ok(())).unwrap();
    pass(&ms, remote_project);
    assert_eq!(
        fs::read_to_string(inside.join(name)).unwrap(),
        "private first revision"
    );
    let earlier = g(a.bare.path(), &["rev-parse", exchange_ref()]);
    fs::write(inside.join(response), "implemented").unwrap();
    pass(&ms, remote_project);
    pass(&parent, p);
    assert_eq!(
        fs::read_to_string(out.join(response)).unwrap(),
        "implemented"
    );
    assert!(out.join(name).exists());
    assert!(g(a.work.path(), &["ls-files", "--", "docs/remote-req"]).is_empty());
    let route = list(&parent, p).unwrap().pop().unwrap();
    let revision = route
        .requests
        .iter()
        .find(|r| r.filename == name)
        .unwrap()
        .revision
        .clone()
        .unwrap();
    let mut delayed = rows(&parent).unwrap().pop().unwrap();
    confirm(&parent, &git(), p, &route.id, name, revision.clone()).unwrap();
    delayed.installed.status = "obsolete callback".into();
    assert!(
        delayed.save(&parent.conn.lock().unwrap()).is_err(),
        "stale generation must not replace latest close intent"
    );
    assert!(
        out.join(name).exists(),
        "queued intent must not delete the body"
    );
    drop(parent);
    let parent = AppDb::new(parent_file).unwrap();
    assert!(run_project(&parent, &git(), p)
        .iter()
        .any(|e| e.contains("awaiting fresh")));
    assert!(out.join(name).exists());
    fresh(&parent, Visibility::Private);
    pass(&parent, p);
    pass(&parent, p);
    // Pause immediately before unlinking the already-mirrored body. Even
    // changing away and back to the same login does not revive old evidence.
    before_effect(Boundary::File, |db| {
        on_login_change(db, "other-user").unwrap();
        on_login_change(db, "msowner").unwrap();
    });
    ms.remote_req.0.lock().unwrap().clear();
    fresh(&ms, Visibility::Private);
    let issues = run_project(&ms, &git(), remote_project);
    assert!(
        issues.iter().any(|e| e.contains("credential generation")),
        "{issues:?}"
    );
    assert!(inside.join(name).exists());
    assert!(inside.join(response).exists());
    pass(&ms, remote_project);
    assert!(!out.join(name).exists());
    assert!(!inside.join(name).exists());
    assert!(!inside.join(response).exists());
    fs::write(out.join(name), "new revision after close").unwrap();
    assert!(confirm(&parent, &git(), p, &route.id, name, revision).is_err());
    let marker = out.join("REQ-00001_mail.impl.md");
    fs::write(
        &marker,
        format!(
            "SDH-REQ-Body-SHA256: {}",
            String::from(Revision::of(b"private first revision"))
        ),
    )
    .unwrap();
    pass(&parent, p);
    pass(&ms, remote_project);
    assert_eq!(
        fs::read_to_string(inside.join(name)).unwrap(),
        "new revision after close"
    );
    let unreadable = tempfile::tempdir().unwrap();
    let old_url = topology::TEST_ORIGINS.with(|origins| {
        origins
            .borrow_mut()
            .insert(
                MICROSERVICE.into(),
                unreadable.path().to_str().unwrap().into(),
            )
            .unwrap()
    });
    parent.remote_req.0.lock().unwrap().clear();
    fresh(&parent, Visibility::Private);
    let blocked = run_project(&parent, &git(), p);
    assert!(
        blocked
            .iter()
            .any(|e| e.contains(MICROSERVICE) && e.contains("read")),
        "{blocked:?}"
    );
    assert_eq!(
        fs::read_to_string(out.join(name)).unwrap(),
        "new revision after close"
    );
    topology::TEST_ORIGINS
        .with(|origins| origins.borrow_mut().insert(MICROSERVICE.into(), old_url));

    // If the local peer appears later, the failed/assigned remote route still
    // owns only REQ files. A NOTE continues on the original local lane.
    let peer_checkout = tempfile::tempdir().unwrap();
    parent
        .set_repo_local_path(peer, peer_checkout.path().to_str())
        .unwrap();
    let local_outbox = sync::outbox_dir(a.work.path(), "ms-repo");
    fs::create_dir_all(&local_outbox).unwrap();
    fs::write(local_outbox.join(name), "old local copy").unwrap();
    fs::write(
        local_outbox.join("REQ-00001_mail.impl.md"),
        "not authorized by this fixture",
    )
    .unwrap();
    fs::write(local_outbox.join("NOTE-00001_local.md"), "local note").unwrap();
    let local = sync::sync_peer_pair_ctx(
        Some(&parent),
        &parent.get_repository(a_id).unwrap(),
        &parent.get_repository(peer).unwrap(),
    );
    assert!(local.errors.is_empty(), "{:?}", local.errors);
    let local_inbox = sync::inbox_dir(peer_checkout.path(), "parent-repo");
    assert!(!local_inbox.join(name).exists());
    assert!(local_inbox.join("NOTE-00001_local.md").exists());
    assert!(
        local_outbox.join(name).exists(),
        "local REQ teardown must stay fenced"
    );

    // A reflog rewind to a once-valid lane must not reopen a stale request.
    let current = g(a.bare.path(), &["rev-parse", exchange_ref()]);
    g(a.bare.path(), &["update-ref", exchange_ref(), &earlier]);
    ms.remote_req.0.lock().unwrap().clear();
    fresh(&ms, Visibility::Private);
    let rewind = run_project(&ms, &git(), remote_project);
    assert!(
        rewind.iter().any(|e| e.contains("continuity")),
        "{rewind:?}"
    );
    assert_eq!(
        fs::read_to_string(inside.join(name)).unwrap(),
        "new revision after close"
    );
    g(a.bare.path(), &["update-ref", exchange_ref(), &current]);
    // A marker bound to the old body is not a close intent. A locally
    // authored marker naming the new bytes may close without a source commit.
    pass(&parent, p);
    assert!(out.join(name).exists());
    fs::write(
        &marker,
        format!(
            "SDH-REQ-Body-SHA256: {}",
            String::from(Revision::of(b"new revision after close"))
        ),
    )
    .unwrap();
    pass(&parent, p);
    pass(&parent, p);
    assert!(!out.join(name).exists());
    assert!(!marker.exists());
    pass(&ms, remote_project);
    assert!(!inside.join(name).exists());
    let old_tip = g(a.bare.path(), &["rev-parse", exchange_ref()]);
    fs::write(out.join(name), "must not dispatch after revoke").unwrap();
    let route_id = route.id.clone();
    before_effect(Boundary::Push, move |db| {
        set_revoked(db, p, &route_id).unwrap()
    });
    parent.remote_req.0.lock().unwrap().clear();
    fresh(&parent, Visibility::Private);
    let issues = run_project(&parent, &git(), p);
    assert!(
        issues.iter().any(|e| e.contains("push not dispatched")),
        "{issues:?}"
    );
    assert_eq!(list(&parent, p).unwrap()[0].status, "revocation queued");
    assert_eq!(g(a.bare.path(), &["rev-parse", exchange_ref()]), old_tip);
    assert!(out.join(name).exists());
    pass(&parent, p);
    assert_eq!(list(&parent, p).unwrap()[0].status, "revoked");
    assert_ne!(g(a.bare.path(), &["rev-parse", exchange_ref()]), old_tip);
    assert_eq!(
        [
            g(a.bare.path(), &["rev-parse", "dev"]),
            g(b.bare.path(), &["rev-parse", "dev"])
        ],
        base
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn enrolled_third_checkout_sends_and_receives_only_the_bound_remote_req() {
    enrolled_third_checkout(Visibility::Private);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "spawns git: slow on Windows; run with --include-ignored"
)]
fn public_enrolled_third_checkout_requires_consent_before_first_source_ref() {
    enrolled_third_checkout(Visibility::Public);
}

fn enrolled_third_checkout(visibility: Visibility) {
    let ExchangeFixture {
        a,
        b,
        _db_dir,
        parent_file,
        parent,
        ms,
        p,
        remote_project,
        a_id,
        base,
        ..
    } = exchange_fixture_with_visibility(visibility);
    let _writer = sync::shared::fixture_writer_version_guard("1.25.3");
    let git = git();
    let root = a.work.path();
    let url = git_sync::github_clone_url(SERVER);
    let local_origin = a.bare.path().to_string_lossy().replace('\\', "/");
    let fixture_origin = |root: &Path| {
        g(
            root,
            &["config", &format!("url.{local_origin}.insteadOf"), &url],
        )
    };
    fixture_origin(root);
    g(root, &["fetch", "origin"]);
    g(root, &["merge", "--ff-only", "origin/dev"]);
    let control = root.join(topology::ss::STRUCTURE_REL_PATH);
    let mut structure: topology::ss::ProjectStructure =
        serde_json::from_slice(&fs::read(&control).unwrap()).unwrap();
    structure.participants.push(topology::ss::Participant {
        login: "helper".into(),
        branch: "helper-dev".into(),
        band_start: 500_000,
    });
    fs::write(&control, topology::ss::serialize_structure(&structure)).unwrap();
    // Seed ordinary files before chronology activation, just as an existing
    // shared checkout would. A post-activation fixture skeleton has no clock.
    let todo =
        "## v1.25.3\n\n- [ ] T-000001 | Original ordinary task | 1 | medium | open | 2025-12-08\n";
    sync::shared::test_support::write(root, "docs/todo.md", todo);
    let attrs = include_str!("../../../../templates/_global/.gitattributes.tmpl");
    parent
        .upsert_template_file("_global", ".gitattributes.tmpl", attrs, false)
        .unwrap();
    sync::gitattributes::sync_gitattributes_section(
        &sync::shared::gitattributes_template_for(attrs, true),
        root,
    )
    .unwrap();
    let version_dir = root.join(".sdh/app-versions");
    fs::create_dir_all(&version_dir).unwrap();
    for name in ["parentowner", "helper"] {
        fs::write(
            version_dir.join(format!("{name}.json")),
            r#"{"app_version":"1.25.3"}"#,
        )
        .unwrap();
    }
    g(
        root,
        &["add", "-f", ".sdh", "docs/todo.md", ".gitattributes"],
    );
    g(
        root,
        &[
            "commit",
            "-m",
            "fixture enrolls helper and declares compatible writers",
        ],
    );
    g(root, &["push", "origin", "dev", "dev:helper-dev"]);
    parent.set_shared_mode(a_id, true).unwrap();
    let update = |root: &Path, branch: &str| {
        g(root, &["fetch", "origin"]);
        g(root, &["merge", "--ff-only", &format!("origin/{branch}")]);
    };
    for _ in 0..7 {
        sync::shared::maintain_chronology(&parent, &git, a_id);
        update(root, "dev");
        if fs::read_to_string(root.join(".sdh/protocol.json"))
            .is_ok_and(|s| s.contains(r#""chronology": 3"#))
        {
            break;
        }
    }
    let protocol = fs::read_to_string(root.join(".sdh/protocol.json")).unwrap();
    assert!(
        protocol.contains(r#""chronology": 3"#),
        "{protocol}\n{:?}",
        sync::shared::maintenance_status(&parent, a_id).detail
    );
    parent.set_autocommit_branch(a_id, Some("dev")).unwrap();

    let helper_checkout = tempfile::tempdir().unwrap();
    let helper_root = helper_checkout.path();
    g(
        helper_root,
        &["clone", "-b", "helper-dev", &local_origin, "."],
    );
    g(helper_root, &["remote", "set-url", "origin", &url]);
    fixture_origin(helper_root);
    let helper_file = _db_dir.path().join("helper.sqlite");
    let helper = AppDb::new(helper_file.clone()).unwrap();
    helper.set_setting("github_login", "helper").unwrap();
    helper
        .upsert_template_file("_global", ".gitattributes.tmpl", attrs, false)
        .unwrap();
    let h = helper
        .create_project("Contributor", None, "standard")
        .unwrap()
        .id;
    let helper_id = add(&helper, h, SERVER, 11, Some(helper_root));
    helper
        .set_shared_role(helper_id, Some("contributor"))
        .unwrap();
    helper
        .set_autocommit_branch(helper_id, Some("helper-dev"))
        .unwrap();
    let mut imported = topology::ss::read_shared_import(&helper, helper_id);
    imported.pinned_dev_branch = Some("dev".into());
    topology::ss::write_shared_import(&helper, helper_id, &imported).unwrap();

    let sync_pass = |db: &AppDb, p| {
        if db.github_login().as_deref() != Some("helper") {
            db.remote_req.0.lock().unwrap().clear();
            fresh(db, visibility);
        }
        let result = sync::project_sync::run_project_sync_in(db, p, None).unwrap();
        eprintln!("{:?}: {:?}", db.github_login(), result.errors);
        result
            .errors
            .into_iter()
            .filter_map(|e| (e.subject == "Remote REQ").then_some(e.detail.unwrap_or_default()))
            .collect::<Vec<_>>()
    };
    let run = |db: &AppDb, p| {
        let issues = sync_pass(db, p);
        assert!(
            issues.is_empty(),
            "{:?}: {issues:#?}\n{}",
            db.github_login(),
            std::backtrace::Backtrace::force_capture()
        );
    };
    let submit_helper = |helper: &AppDb| {
        for req in requests(helper) {
            let mut facts = facts("helper", visibility);
            if visibility == Visibility::Private {
                assert_eq!(req.repos.len(), 1);
                assert_eq!(req.repos[0].full_name, SERVER);
                facts.repos.retain(|r| r.full_name == SERVER);
            } else {
                assert_eq!(req.repos.len(), 2);
                assert!(req
                    .repos
                    .iter()
                    .any(|r| r.full_name == SERVER && r.github_id == Some(11)));
                assert!(req
                    .repos
                    .iter()
                    .any(|r| r.full_name == MICROSERVICE && r.github_id == Some(21)));
                assert!(facts.repos.iter().all(|r| !r.can_administer));
            }
            assert!(submit(helper, req.request_id, &facts));
        }
    };
    if visibility == Visibility::Public {
        parent.remote_req.0.lock().unwrap().clear();
        let mut mixed = facts("parentowner", visibility);
        mixed
            .repos
            .iter_mut()
            .find(|r| r.full_name == MICROSERVICE)
            .unwrap()
            .visibility = Visibility::Private;
        for req in requests(&parent) {
            assert!(submit(&parent, req.request_id, &mixed));
        }
        let issues = run_project(&parent, &git, p);
        assert!(
            issues
                .iter()
                .any(|e| e.contains("cannot be published to a public writer")),
            "{issues:?}"
        );
        assert!(g(
            a.bare.path(),
            &["ls-tree", "-r", "dev", "--", ".sdh/remote-req"]
        )
        .is_empty());
        assert!(sync::shared::test_support::g_may_fail(
            a.bare.path(),
            &["show-ref", "--verify", exchange_ref()]
        )
        .status
        .code()
        .is_some_and(|c| c != 0));
    }
    for _ in 0..3 {
        run(&parent, p);
        run(&ms, remote_project);
    }
    let out = list(&parent, p).unwrap().remove(0).outbox;
    let inbox = list(&ms, remote_project).unwrap().remove(0).inbox;
    if visibility == Visibility::Public {
        let key = out.rsplit('/').next().unwrap();
        let metadata = g(
            a.bare.path(),
            &["show", &format!("dev:.sdh/remote-req/{key}.json")],
        );
        let scope: serde_json::Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(scope["active"], true);
        assert_eq!(
            scope["public"],
            serde_json::json!({"format": 1, "anchor_id": 11, "reverse": false})
        );
        assert_eq!(scope["binding"]["sender_writer"]["github_id"], 11);
        assert_eq!(scope["binding"]["recipient_writer"]["github_id"], 21);
    }
    let name = "REQ-042_authorized.md";
    let receipt = "REQ-042_authorized.response.md";
    let draft_path = format!("{out}/{name}");
    let reply_path = format!("{out}/{receipt}");
    fs::create_dir_all(helper_root.join(&out)).unwrap();
    fs::write(helper_root.join(&draft_path), "participant draft\n").unwrap();
    let uninstalled = format!(
        "docs/remote-req/outbox/{}/REQ-042_uninstalled.md",
        "a".repeat(64)
    );
    sync::shared::test_support::write(helper_root, &uninstalled, "other route private text");
    sync::shared::test_support::write(
        helper_root,
        &format!("{out}/nested/REQ-042_hidden.md"),
        "nested private text",
    );
    sync::shared::test_support::write(helper_root, &reply_path, "forged response");
    let exchange_before = g(a.bare.path(), &["rev-parse", exchange_ref()]);
    let issues = sync_pass(&helper, h);
    assert!(
        issues.iter().any(|e| e.contains("awaiting fresh")),
        "{issues:?}"
    );
    assert!(g(
        a.bare.path(),
        &["ls-tree", "-r", "--name-only", "helper-dev", "--", &out]
    )
    .is_empty());
    submit_helper(&helper);
    if visibility == Visibility::Public {
        // A full Windows run can outlive the fixture's one-hour evidence
        // window. Answer an actual new probe as the UI would, never a consent
        // request, then require the same result as a pass with fresh evidence.
        // One round must serve both active directions.
        let expired = ": awaiting fresh GitHub evidence for the enrolled REQ writer repo";
        let helper_pass = || {
            let issues = sync_pass(&helper, h);
            if !issues.is_empty() && issues.iter().all(|e| e.ends_with(expired)) {
                submit_helper(&helper);
                return sync_pass(&helper, h);
            }
            issues
        };
        let pump = || {
            for _ in 0..3 {
                for (db, project) in [(&helper, h), (&parent, p), (&ms, remote_project)] {
                    let issues = if std::ptr::eq(db, &helper) {
                        helper_pass()
                    } else {
                        sync_pass(db, project)
                    };
                    assert!(
                        issues.iter().all(
                            |e| e.contains("awaiting fresh") || e.contains("explicit approval")
                        ),
                        "{issues:?}"
                    );
                    if std::ptr::eq(db, &helper) {
                        submit_helper(&helper);
                    }
                }
            }
        };
        let absent = |bare: &Path, refs: &[&str], secret: &str| {
            for rev in refs {
                let result =
                    sync::shared::test_support::g_may_fail(bare, &["grep", "-F", secret, rev]);
                assert_eq!(result.status.code(), Some(1), "{rev}: {result:?}");
            }
        };
        let approve_draft = |db: &AppDb, project, filename, writer| {
            let routes = list(db, project).unwrap();
            let (route, draft) = routes
                .iter()
                .filter_map(|r| {
                    r.requests
                        .iter()
                        .find(|req| {
                            req.filename == filename
                                && req.sender == writer
                                && req.public_candidate.is_some()
                        })
                        .map(|req| (r, req))
                })
                .next()
                .expect("exact pending public draft in Requirements");
            assert!(publish_public(
                db,
                &git,
                project,
                &route.id,
                filename,
                "wrong/sender",
                draft.public_candidate.clone().unwrap(),
                draft.public_review.clone(),
            )
            .is_err());
            publish_public(
                db,
                &git,
                project,
                &route.id,
                filename,
                writer,
                draft.public_candidate.clone().unwrap(),
                draft.public_review.clone(),
            )
            .unwrap();
        };
        fs::remove_file(helper_root.join(&reply_path)).unwrap();
        pump();
        let a_refs = ["dev", "helper-dev", exchange_ref()];
        let b_refs = ["dev", exchange_ref()];
        absent(a.bare.path(), &a_refs, "participant draft");
        absent(b.bare.path(), &b_refs, "participant draft");
        assert_eq!(
            g(a.bare.path(), &["rev-parse", exchange_ref()]),
            exchange_before
        );
        approve_draft(&helper, h, name, SERVER);
        pump();
        assert_eq!(
            g(
                a.bare.path(),
                &["show", &format!("helper-dev:{draft_path}")]
            ),
            "participant draft"
        );
        assert!(g(
            a.bare.path(),
            &["grep", "-F", "participant draft", exchange_ref()]
        )
        .contains(name));
        assert_eq!(
            fs::read_to_string(b.work.path().join(&inbox).join(name)).unwrap(),
            "participant draft\n"
        );

        fs::write(
            b.work.path().join(&inbox).join(receipt),
            "public reply awaiting approval\n",
        )
        .unwrap();
        pump();
        absent(a.bare.path(), &a_refs, "public reply awaiting approval");
        absent(b.bare.path(), &b_refs, "public reply awaiting approval");
        approve_draft(&ms, remote_project, name, SERVER);
        pump();
        assert!(g(
            b.bare.path(),
            &[
                "grep",
                "-F",
                "public reply awaiting approval",
                exchange_ref()
            ]
        )
        .contains(receipt));
        assert_eq!(
            g(
                a.bare.path(),
                &["show", &format!("helper-dev:{reply_path}")]
            ),
            "public reply awaiting approval"
        );

        // Track the already disclosed revision, edit it again, and force
        // an ordinary app-managed commit on the adjacent task path.
        fs::write(
            helper_root.join(&draft_path),
            "changed body is not public\n",
        )
        .unwrap();
        sync::shared::test_support::write(
            helper_root,
            "docs/todo.md",
            &todo.replace("Original ordinary task", "Ordinary public app commit"),
        );
        pump();
        assert!(g(a.bare.path(), &["show", "helper-dev:docs/todo.md"])
            .contains("Ordinary public app commit"));
        absent(a.bare.path(), &a_refs, "changed body is not public");
        absent(b.bare.path(), &b_refs, "changed body is not public");
        let marker_path = format!("{out}/REQ-042_authorized.impl.md");
        sync::shared::test_support::write(
            helper_root,
            &marker_path,
            &format!(
                "{}\nprivate marker notes must remain local\n",
                sync_pass::marker_line(Revision::of(b"participant draft\n"))
            ),
        );
        assert_eq!(
            fs::read_to_string(helper_root.join(&draft_path)).unwrap(),
            "changed body is not public\n"
        );

        // Reverse direction: the same participant is now an author of a
        // response, and the reviewed request hash is part of their consent.
        let reverse_name = "REQ-043_reverse.md";
        let reverse_response = "REQ-043_reverse.response.md";
        let ms_out = list(&ms, remote_project).unwrap().remove(0).outbox;
        let a_in = list(&parent, p).unwrap().remove(0).inbox;
        fs::write(
            b.work.path().join(&ms_out).join(reverse_name),
            "reverse public request\n",
        )
        .unwrap();
        approve_draft(&ms, remote_project, reverse_name, MICROSERVICE);
        // Also exercise renewal on fast runners, without waiting for expiry.
        helper.remote_req.0.lock().unwrap().clear();
        let issues = helper_pass();
        assert!(
            !issues.iter().any(|e| e.contains("awaiting fresh")),
            "{issues:?}"
        );
        pump();
        absent(
            a.bare.path(),
            &a_refs,
            "private marker notes must remain local",
        );
        absent(
            b.bare.path(),
            &b_refs,
            "private marker notes must remain local",
        );
        // The participant publishes a checked replica on one pass, then
        // ordinary Phase A installs that ref on the next pass.
        let inbound = format!("{a_in}/{reverse_name}");
        for _ in 0..2 {
            if helper_root.join(&inbound).is_file() {
                break;
            }
            let issues = helper_pass();
            assert!(issues.is_empty(), "{issues:?}");
        }
        let reverse_path = format!("{a_in}/{reverse_response}");
        assert_eq!(
            fs::read_to_string(helper_root.join(&inbound))
                .unwrap_or_else(|err| panic!(
                    "{err}; inbound {inbound}; owner {}; helper {}; checkout {}",
                    g(
                        a.bare.path(),
                        &["ls-tree", "-r", "--name-only", "dev", "--", &a_in]
                    ),
                    g(
                        a.bare.path(),
                        &["ls-tree", "-r", "--name-only", "helper-dev", "--", &a_in]
                    ),
                    g(
                        helper_root,
                        &["status", "--porcelain", "--untracked-files=all"]
                    )
                ))
                .trim_end(),
            "reverse public request"
        );
        fs::write(
            helper_root.join(&reverse_path),
            "participant reverse reply\n",
        )
        .unwrap();
        pump();
        absent(a.bare.path(), &a_refs, "participant reverse reply");
        absent(b.bare.path(), &b_refs, "participant reverse reply");
        approve_draft(&helper, h, reverse_name, MICROSERVICE);
        pump();
        assert_eq!(
            g(
                a.bare.path(),
                &["show", &format!("helper-dev:{reverse_path}")]
            ),
            "participant reverse reply"
        );
        assert!(g(
            a.bare.path(),
            &["grep", "-F", "participant reverse reply", exchange_ref()]
        )
        .contains(reverse_response));
        assert_eq!(
            fs::read_to_string(b.work.path().join(&ms_out).join(reverse_response)).unwrap(),
            "participant reverse reply\n"
        );
        fs::write(
            helper_root.join(&reverse_path),
            "changed reply is not public\n",
        )
        .unwrap();
        pump();
        absent(a.bare.path(), &a_refs, "changed reply is not public");
        absent(b.bare.path(), &b_refs, "changed reply is not public");
        let routes = list(&helper, h).unwrap();
        let (route, draft) = routes
            .iter()
            .find_map(|r| {
                r.requests
                    .iter()
                    .find(|req| req.filename == reverse_name && req.public_candidate.is_some())
                    .map(|req| (r, req))
            })
            .expect("changed reply requires a new review");
        let mut wrong_body = draft.public_review.clone().unwrap();
        wrong_body.body = Some(Revision::of(b"some other request"));
        assert!(publish_public(
            &helper,
            &git,
            h,
            &route.id,
            reverse_name,
            MICROSERVICE,
            draft.public_candidate.clone().unwrap(),
            Some(wrong_body)
        )
        .is_err());
        fs::write(
            helper_root.join(&reverse_path),
            "reply edited during review\n",
        )
        .unwrap();
        assert!(publish_public(
            &helper,
            &git,
            h,
            &route.id,
            reverse_name,
            MICROSERVICE,
            draft.public_candidate.clone().unwrap(),
            draft.public_review.clone()
        )
        .is_err());
        pump();
        absent(a.bare.path(), &a_refs, "reply edited during review");
        absent(b.bare.path(), &b_refs, "reply edited during review");
        approve_draft(&helper, h, reverse_name, MICROSERVICE);
        let parent_route = list(&parent, p).unwrap().remove(0);
        let control_path = format!(
            "dev:.sdh/remote-req/{}.json",
            a_in.rsplit('/').next().unwrap()
        );
        let read_control = || -> serde_json::Value {
            serde_json::from_str(&g(a.bare.path(), &["show", &control_path])).unwrap()
        };
        let live = read_control();
        assert_eq!(live["active"], true);
        let generation: Uuid = serde_json::from_value(live["consent"].clone()).unwrap();
        set_revoked(&parent, p, &parent_route.id).unwrap();
        run(&parent, p);
        assert_eq!(list(&parent, p).unwrap()[0].status, "revoked");
        assert_eq!(
            read_control(),
            serde_json::json!({"format": 1, "retired": [generation]})
        );
        let issues = helper_pass();
        assert!(issues.is_empty(), "{issues:?}");
        absent(a.bare.path(), &a_refs, "reply edited during review");
        absent(b.bare.path(), &b_refs, "reply edited during review");
        assert!(publish_public(
            &helper,
            &git,
            h,
            &route.id,
            reverse_name,
            MICROSERVICE,
            draft.public_candidate.clone().unwrap(),
            draft.public_review.clone()
        )
        .is_err());
        assert_eq!(g(b.bare.path(), &["rev-parse", "dev"]), base[1]);
        return;
    }
    run(&helper, h);
    let lane_tip = g(
        helper_root,
        &["log", "-1", "--format=%H", "--", &draft_path],
    );
    let lane_parent = g(helper_root, &["rev-parse", &format!("{lane_tip}^")]);
    assert!(sync::shared::test_support::recognizes_transport_commit(
        &git,
        helper_root,
        &lane_parent,
        &lane_tip
    ));
    let forged = git_sync::commit_files_onto_rev(
        &git,
        helper_root,
        &lane_tip,
        &[git_sync::FileChange {
            rel_path: uninstalled.clone().into(),
            content: Some(git_sync::FileContent::Bytes(
                b"not a paired document".to_vec(),
            )),
        }],
        "chore(sdh-sync): publish remote req lane\n\nSDH-Participant: helper",
        sync::autocommit::SDH_COMMIT_NAME,
        sync::autocommit::SDH_COMMIT_EMAIL,
    )
    .unwrap()
    .unwrap();
    assert!(!sync::shared::test_support::recognizes_transport_commit(
        &git,
        helper_root,
        &lane_tip,
        &forged
    ));
    assert_eq!(
        g(a.bare.path(), &["rev-parse", exchange_ref()]),
        exchange_before
    );
    assert_eq!(
        g(
            a.bare.path(),
            &["show", &format!("helper-dev:{draft_path}")]
        ),
        "participant draft"
    );
    assert_eq!(
        g(
            a.bare.path(),
            &[
                "ls-tree",
                "-r",
                "--name-only",
                "helper-dev",
                "--",
                "docs/remote-req"
            ]
        ),
        draft_path
    );
    fs::remove_file(helper_root.join(&reply_path)).unwrap();
    drop(helper);
    let helper = AppDb::new(helper_file.clone()).unwrap();
    // Phase B has an ordinary edit to deliver while the REQ pass is
    // publishing the separately checked participant draft on the owner tip.
    sync::shared::test_support::write(
        root,
        "docs/todo.md",
        &todo.replace("Original ordinary task", "Interleaved ordinary task"),
    );
    run(&parent, p);
    run(&parent, p);
    run(&ms, remote_project);
    let received = b.work.path().join(&inbox).join(name);
    assert_eq!(
        fs::read_to_string(&received).unwrap(),
        "participant draft\n"
    );
    let owner_draft = root.join(&draft_path);
    for _ in 0..3 {
        if owner_draft.is_file() {
            break;
        }
        run(&parent, p);
    }
    assert_eq!(
        fs::read_to_string(&owner_draft).unwrap_or_else(|err| panic!(
            "{err}; status {:?}; refs {}; checkout {}",
            parent.get_shared_state(a_id).unwrap().shared_status_detail,
            g(root, &["rev-parse", "HEAD", "origin/dev"]),
            g(root, &["status", "--porcelain", "--untracked-files=all"])
        )),
        "participant draft\n"
    );
    fs::write(
        b.work.path().join(&inbox).join(receipt),
        "recipient receipt\n",
    )
    .unwrap();
    run(&ms, remote_project);
    run(&ms, remote_project);
    let expected_reply = String::from("recipient receipt");
    let found = g(
        b.bare.path(),
        &["grep", "-F", &expected_reply, exchange_ref()],
    );
    assert!(found.contains(receipt), "{found}");
    run(&parent, p);
    run(&parent, p);
    assert_eq!(
        g(a.bare.path(), &["show", &format!("dev:{reply_path}")]),
        expected_reply
    );
    // A long Windows run can expire a first ticket before the return pass.
    // Let the ordinary pass reissue it, then submit fresh same-repo facts.
    for _ in 0..3 {
        let issues = sync_pass(&helper, h);
        if !issues.is_empty() {
            assert!(
                issues
                    .iter()
                    .all(|e| e.contains("fresh") || e.contains("unverified")),
                "{issues:?}"
            );
            submit_helper(&helper);
        }
        if helper_root.join(&reply_path).is_file() {
            break;
        }
    }
    assert_eq!(
        g(
            a.bare.path(),
            &["show", &format!("helper-dev:{reply_path}")]
        ),
        expected_reply
    );
    assert_eq!(
        fs::read_to_string(helper_root.join(&reply_path))
            .unwrap()
            .trim_end_matches(['\r', '\n']),
        "recipient receipt"
    );
    let ordinary_on_owner = g(a.bare.path(), &["show", "dev:docs/todo.md"]);
    let ordinary_on_helper = g(a.bare.path(), &["show", "helper-dev:docs/todo.md"]);
    eprintln!(
        "interleaved task: owner={ordinary_on_owner:?}; helper={ordinary_on_helper:?}; status={:?}; owner checkout={:?}",
        parent.get_shared_state(a_id).unwrap().shared_status_detail,
        fs::read_to_string(root.join("docs/todo.md")).unwrap()
    );
    assert_eq!(g(b.bare.path(), &["rev-parse", "dev"]), base[1]);
    assert_eq!(
        g(
            b.bare.path(),
            &["for-each-ref", "--format=%(refname)", "refs/heads"]
        ),
        "refs/heads/dev\nrefs/heads/sdh/req-exchange"
    );
    assert_eq!(
        g(
            a.bare.path(),
            &["for-each-ref", "--format=%(refname)", "refs/heads"]
        ),
        "refs/heads/dev\nrefs/heads/helper-dev\nrefs/heads/sdh/req-exchange"
    );
    g(b.work.path(), &["add", "-A"]);
    assert!(!g(b.work.path(), &["diff", "--cached", "--name-only"]).contains("docs/remote-req"));

    // Leave an unpublished old consent close, response, and offline
    // participant draft in their original paths. Neither the contributor
    // nor its checkout is running during revoke/renewal.
    parent.remote_req.0.lock().unwrap().clear();
    fresh(&parent, Visibility::Private);
    let parent_route = list(&parent, p).unwrap().remove(0);
    let revision = Revision::of(b"participant draft\n");
    confirm(&parent, &git, p, &parent_route.id, name, revision).unwrap();
    let stale = format!("{out}/REQ-043_offline.md");
    let marker = format!("{out}/REQ-042_authorized.impl.md");
    sync::shared::test_support::write(helper_root, &stale, "untouched old draft");
    sync::shared::test_support::write(
        helper_root,
        &marker,
        &format!(
            "SDH-REQ-Body-SHA256: {}\n",
            String::from(Revision::of(b"participant draft\n"))
        ),
    );
    let ms_reply = b.work.path().join(&inbox).join(receipt);
    fs::write(&ms_reply, "untouched old response").unwrap();
    let ms_route = list(&ms, remote_project).unwrap().remove(0);
    set_revoked(&parent, p, &parent_route.id).unwrap();
    set_revoked(&ms, remote_project, &ms_route.id).unwrap();
    run(&parent, p);
    run(&ms, remote_project);
    assert_eq!(list(&parent, p).unwrap()[0].status, "revoked");
    assert_eq!(list(&ms, remote_project).unwrap()[0].status, "revoked");

    let m = parent.list_project_microservices(p).unwrap()[0];
    let review = prepare(
        &parent,
        &git,
        Registration {
            project_id: p,
            microservice_project_id: Some(m),
            link: None,
        },
    )
    .unwrap();
    fresh(&parent, Visibility::Private);
    let link = approve(&parent, &git, review.request_id, false)
        .unwrap()
        .unwrap();
    let review = prepare(
        &ms,
        &git,
        Registration {
            project_id: remote_project,
            microservice_project_id: None,
            link: Some(link),
        },
    )
    .unwrap();
    fresh(&ms, Visibility::Private);
    approve(&ms, &git, review.request_id, false).unwrap();
    for _ in 0..3 {
        run(&parent, p);
        run(&ms, remote_project);
    }
    let control_path = format!(".sdh/remote-req/{}.json", out.rsplit('/').next().unwrap());
    let control = g(a.bare.path(), &["show", &format!("dev:{control_path}")]);
    let scope: serde_json::Value = serde_json::from_str(&control).unwrap();
    assert_eq!(scope["active"], true);
    assert_eq!(scope["renewed"], true);
    assert_eq!(
        fs::read_to_string(&received).unwrap(),
        "participant draft\n",
        "renewed consent did not dispatch the stale close"
    );
    let stale_reply = sync::shared::test_support::g_may_fail(
        b.bare.path(),
        &["grep", "-F", "untouched old response", exchange_ref()],
    );
    assert_eq!(stale_reply.status.code(), Some(1), "{stale_reply:?}");
    assert!(!list(&parent, p).unwrap()[0]
        .requests
        .iter()
        .any(|req| req.closing));
    let exchange_after_renew = g(a.bare.path(), &["rev-parse", exchange_ref()]);
    let peer_after_renew = g(b.bare.path(), &["rev-parse", exchange_ref()]);

    drop(helper);
    let helper = AppDb::new(helper_file.clone()).unwrap();
    let issues = sync_pass(&helper, h);
    assert!(
        issues.iter().any(|e| e.contains("awaiting fresh")),
        "{issues:?}"
    );
    submit_helper(&helper);
    run(&helper, h);
    drop(helper);
    let helper = AppDb::new(helper_file).unwrap();
    let issues = sync_pass(&helper, h);
    assert!(
        issues.iter().any(|e| e.contains("awaiting fresh")),
        "{issues:?}"
    );
    submit_helper(&helper);
    run(&helper, h);
    drop(parent);
    let parent = AppDb::new(parent_file).unwrap();
    run(&parent, p);
    run(&ms, remote_project);

    assert_eq!(
        g(a.bare.path(), &["rev-parse", exchange_ref()]),
        exchange_after_renew
    );
    assert_eq!(
        g(b.bare.path(), &["rev-parse", exchange_ref()]),
        peer_after_renew
    );
    assert_eq!(
        fs::read_to_string(helper_root.join(&stale)).unwrap(),
        "untouched old draft"
    );
    assert!(helper_root.join(&marker).is_file());
    assert_eq!(
        fs::read_to_string(ms_reply).unwrap(),
        "untouched old response"
    );
    assert!(g(
        a.bare.path(),
        &[
            "ls-tree",
            "-r",
            "--name-only",
            "helper-dev",
            "--",
            &stale,
            &marker
        ]
    )
    .is_empty());
    fs::write(helper_root.join(&stale), "new edit after renewal").unwrap();
    for _ in 0..3 {
        let issues = sync_pass(&helper, h);
        if issues.is_empty() {
            break;
        }
        assert!(
            issues.iter().all(|e| e.contains("awaiting fresh")),
            "{issues:?}"
        );
        submit_helper(&helper);
    }
    assert_eq!(
        g(a.bare.path(), &["show", &format!("helper-dev:{stale}")]),
        "new edit after renewal"
    );
    run(&parent, p);
    run(&parent, p);
    run(&ms, remote_project);
    assert_eq!(
        fs::read_to_string(b.work.path().join(&inbox).join("REQ-043_offline.md")).unwrap(),
        "new edit after renewal"
    );
    assert!(
        ordinary_on_owner.contains("Interleaved ordinary task")
            && ordinary_on_helper.contains("Interleaved ordinary task"),
        "interleaved task did not converge: owner={ordinary_on_owner:?}, helper={ordinary_on_helper:?}"
    );
}

fn exchange_ref() -> &'static str {
    "refs/heads/sdh/req-exchange"
}

#[test]
fn audience_checks_do_not_treat_endpoint_access_as_publication_consent() {
    let link = fixture_link();
    let mut facts = facts("msowner", Visibility::Private);
    facts.repos[1].visibility = Visibility::Public;
    assert!(
        registration::check_facts(&link, MICROSERVICE, "msowner", &facts)
            .unwrap_err()
            .contains("private topology")
    );
    facts.repos[1].visibility = Visibility::Private;
    facts.repos[1].can_administer = false;
    assert!(
        registration::check_facts(&link, MICROSERVICE, "msowner", &facts)
            .unwrap_err()
            .contains("administration")
    );
    facts.repos[1].can_administer = true;
    facts.repos[0].github_id = 111;
    assert!(registration::check_facts(&link, MICROSERVICE, "msowner", &facts).is_err());
}

pub(super) fn fixture_link() -> Link {
    Link {
        version: 1,
        anchor: Identity {
            owner: "parentowner".into(),
            pointer: topology::Pointer {
                format: 1,
                anchor: SERVER.into(),
                project_uuid: Uuid::new_v4(),
                dev_ref: "dev".into(),
            },
        },
        server: SERVER.into(),
        microservice: MICROSERVICE.into(),
        server_id: Some(11),
        microservice_id: Some(21),
        anchor_id: Some(11),
    }
}

#[test]
fn credential_generation_fences_existing_probe_on_another_connection() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("generation.sqlite");
    let commands = AppDb::new(file.clone()).unwrap();
    let sync = AppDb::new(file).unwrap();
    on_login_change(&commands, "msowner").unwrap();
    let before = credentials(&sync.conn.lock().unwrap()).unwrap();
    let probe = probe(&fixture_link(), 1, MICROSERVICE, &before, false);
    let id = probe.req.request_id;
    let ticket = probe.ticket();
    sync.remote_req
        .0
        .lock()
        .unwrap()
        .insert("review".into(), probe);
    assert!(submit(&sync, id, &facts("msowner", Visibility::Private)));
    with_authority(&sync, &before, Some(("review", &ticket)), false, |_, _| {
        Ok(())
    })
    .unwrap();
    change_pat(&commands, false, || {
        assert!(requests(&sync).is_empty());
        Ok(())
    })
    .unwrap();
    assert_ne!(
        credentials(&sync.conn.lock().unwrap()).unwrap().epoch,
        before.epoch
    );
    assert!(
        sync.remote_req.0.lock().unwrap().contains_key("review"),
        "different in-memory queue"
    );
    assert!(!submit(&sync, id, &facts("msowner", Visibility::Private)));
    assert!(
        with_authority::<()>(&sync, &before, Some(("review", &ticket)), false, |_, _| {
            panic!("stale probe must not enter a mutation fence")
        })
        .unwrap_err()
        .contains("credential generation")
    );
}
