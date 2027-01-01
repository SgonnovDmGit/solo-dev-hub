use super::test_support::*;
use super::*;
use std::fs;
use std::process::Command;

#[test]
#[ignore = "spawns git: slow on Windows"]
fn req_intent_only_on_enrolled_tip_is_fenced_without_editing_stale_head() {
    use super::super::local_req_closure::{before_mirror, deletion_fences};
    let fx = two_installs();
    let (db, id, root) = (&fx.main_db, fx.main_repo, &fx.main_dir);
    db.set_shared_mode(id, true).unwrap();
    db.set_shared_role(id, Some("main")).unwrap();
    let mut structure = ss::build_structure(db, id, "Owner", None).unwrap();
    structure.participants.push(ss::Participant {
        login: "helper".into(),
        branch: "helper-dev".into(),
        band_start: 500_000,
    });
    ss::write_structure_if_changed(root, &structure).unwrap();
    for login in ["Owner", "helper"] {
        write_own_app_version(root, login).unwrap();
    }
    g(root, &["add", "."]);
    g(root, &["commit", "-qm", "enroll"]);
    let protocol = edit_clocks::ProtocolFile {
        chronology: RECOVERED_CHRONOLOGY_VERSION,
        activated_at: "2025-01-01T00:01:00Z".into(),
        baseline_commit: g(root, &["rev-parse", "HEAD"]),
        disputed_reqs: None,
    };
    write(
        root,
        PROTOCOL_PATH,
        &serde_json::to_string(&protocol).unwrap(),
    );
    g(root, &["add", PROTOCOL_PATH]);
    let author = format!("{SDH_COMMIT_NAME} <{SDH_COMMIT_EMAIL}>");
    g(
        root,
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
    g(root, &["update-ref", "refs/remotes/origin/dev", "HEAD"]);
    g(root, &["switch", "-qc", "helper-dev"]);
    let body = "docs/InOutBox/outbox/reader/REQ-141_exact.md";
    let marker = "docs/InOutBox/outbox/reader/REQ-141_exact.impl.md";
    write(root, body, "on helper only");
    write(root, marker, "");
    g(root, &["add", body, marker]);
    g(root, &["commit", "-qm", "author and close"]);
    g(
        root,
        &["update-ref", "refs/remotes/origin/helper-dev", "HEAD"],
    );
    g(root, &["switch", "-qc", "unrelated", "master"]);
    let head = g(root, &["rev-parse", "HEAD"]);
    write(root, "keep.txt", "index");
    g(root, &["add", "keep.txt"]);
    let index = g(root, &["write-tree"]);
    let dir = fx._tmp.path().join("reader");
    fs::create_dir(&dir).unwrap();
    let reader = db
        .insert_local_repository(
            dir.to_str().unwrap(),
            "reader",
            Some(fx.project_id),
            Some("client"),
        )
        .unwrap();
    let reader = db.get_repository(db.bump_repo_id(reader.id)).unwrap();
    let sender = db.get_repository(id).unwrap();
    let mut out = super::super::PeerChannelOutcome::default();
    let held = before_mirror(Some(db), &sender, &reader, &[], &mut out);
    assert!(held.contains("REQ-141_exact.md"), "{out:?}");
    let fences = deletion_fences(db, &sender).unwrap();
    assert!(fences.contains(body) && fences.contains(marker), "{out:?}");
    assert_eq!(g(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(g(root, &["write-tree"]), index);
    assert!(!root.join(body).exists() && !root.join(marker).exists());
}

#[test]
fn tree_listing_handles_a_large_selection_without_including_neighbors() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    g(root, &["init", "-q"]);
    configure(root);
    let expected = ["docs/selected/one.md", "docs/selected/two.md", "other.md"];
    for path in expected.into_iter().chain(["docs/private.md"]) {
        write(root, path, "fixture\n");
    }
    g(root, &["add", "."]);
    g(root, &["commit", "-qm", "fixture"]);

    let mut paths: Vec<_> = (0..400)
        .map(|i| format!("docs/{}/{i}.md", "unmatched".repeat(16)))
        .collect();
    paths[0] = "docs/selected".into();
    paths[200] = "docs/selected/two.md".into();
    paths[399] = "other.md".into();
    let pinned = g(root, &["rev-parse", "HEAD"]);
    let actual = ls_tree_with_modes(&gb(), root, &pinned, &paths).unwrap();
    assert_eq!(
        actual.keys().map(String::as_str).collect::<Vec<_>>(),
        expected
    );
}

// ----- T-000227: administrator checks and eligibility ---------------------

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn linked_recipient_catches_up_then_delivers_without_moving_dev() {
    let fx = two_installs();
    let root = &fx.main_dir;
    let branch = "Helper/dev";
    let wt = fx._tmp.path().join("helper handoff");
    let w = wt.to_str().unwrap();
    let before = g(root, &["rev-parse", "HEAD"]);
    g(root, &["worktree", "add", "-qb", branch, w]);
    write(&fx.helper_dir, "delivery", "from helper\n");
    g(&fx.helper_dir, &["add", "delivery"]);
    g(&fx.helper_dir, &["commit", "-qm", "delivery"]);
    g(
        &fx.helper_dir,
        &["push", "-q", "origin", "HEAD:refs/heads/Helper/dev"],
    );
    g(root, &["fetch", "-q", "origin"]);
    let remote = fx.remote_rev(branch).unwrap();
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    let mut pass = new_pass(&repo, root, "Owner");
    let git = gb();
    let path = "docs/server-api/api.md";
    let spec = vec!["docs/server-api".into()];
    let update = |pass: &mut RepoPass| settle_recipient(&git, pass, branch, Some(&remote), &spec);
    g(root, &["worktree", "lock", "--reason", "handoff", w]);
    assert!(update(&mut pass).unwrap_err().contains("locked"));
    g(root, &["worktree", "unlock", w]);
    write(&wt, "private", "local\n");
    g(&wt, &["add", "private"]);
    assert!(update(&mut pass).unwrap_err().contains("local changes"));
    assert_eq!(g(&wt, &["rev-parse", "HEAD"]), before);
    assert_eq!(g(&wt, &["show", ":private"]), "local");
    g(&wt, &["stash", "push", "-qm", "keep private change"]);
    update(&mut pass).unwrap();
    assert_eq!(g(&wt, &["rev-parse", "HEAD"]), remote);
    assert_eq!(
        fs::read_to_string(wt.join("delivery")).unwrap(),
        "from helper\n"
    );
    write(root, path, "back to helper\n");
    // As in phase B, dev records the bytes the owner is delivering.
    // Without that history its later edit is indistinguishable from
    // overwriting bytes that only the participant ever held.
    g(root, &["add", path]);
    g(root, &["commit", "-qm", "owner API"]);
    let owner_tip = g(root, &["rev-parse", "HEAD"]);
    assert!(matches!(
        plumb_into_branch(&git, root, branch, &spec, "owner", &[], &None, &mut vec![]).unwrap(),
        BranchCommit::Committed { .. }
    ));
    assert_eq!(
        fs::read_to_string(wt.join(path)).unwrap(),
        "back to helper\n"
    );
    let transport = g(&wt, &["rev-parse", "HEAD"]);
    write(&fx.helper_dir, "second-delivery", "more\n");
    g(&fx.helper_dir, &["add", "second-delivery"]);
    g(&fx.helper_dir, &["commit", "-qm", "second delivery"]);
    g(
        &fx.helper_dir,
        &["push", "-q", "origin", "HEAD:refs/heads/Helper/dev"],
    );
    g(root, &["fetch", "-q", "origin"]);
    let upstream = fx.remote_rev(branch).unwrap();
    pass.driver_ready = true;
    pass.fetched = true;
    settle_recipient(&git, &mut pass, branch, Some(&upstream), &spec).unwrap();
    assert_eq!(
        g(&wt, &["show", "-s", "--format=%P", "HEAD"]),
        format!("{transport} {upstream}")
    );
    pass.recipients = vec![branch.to_string()];
    push_recipients(
        &fx.main_db,
        &git,
        &mut pass,
        Some("dev"),
        &spec,
        &[],
        &None,
        &BTreeSet::new(),
        None,
        false,
    );
    assert_eq!(
        fx.remote_file(branch, path).as_deref(),
        Some("back to helper\n")
    );
    assert_eq!(g(root, &["rev-parse", "HEAD"]), owner_tip);
    assert_eq!(g(&wt, &["status", "--porcelain"]), "");
    let published = fx.remote_rev(branch).unwrap();
    write(&wt, "private.rs", "// private\n");
    g(&wt, &["add", "private.rs"]);
    g(&wt, &["commit", "-qm", "personal work"]);
    let private = g(&wt, &["rev-parse", "HEAD"]);
    write(root, path, "accepted\n");
    settle_recipient(&git, &mut pass, branch, Some(&published), &spec).unwrap();
    assert!(pass.detached_only.contains(&branch.to_ascii_lowercase()));
    push_recipients(
        &fx.main_db,
        &git,
        &mut pass,
        Some("dev"),
        &spec,
        &[],
        &None,
        &BTreeSet::new(),
        None,
        false,
    );
    assert_eq!(fx.remote_file(branch, path).as_deref(), Some("accepted\n"));
    assert_eq!(
        fx.remote_rev(&format!("{branch}^")).as_deref(),
        Some(published.as_str())
    );
    assert_eq!(fx.remote_file(branch, "private.rs"), None);
    assert!(!g_may_fail(&fx.origin, &["cat-file", "-e", &private])
        .status
        .success());
    assert_eq!(g(&wt, &["rev-parse", "HEAD"]), private);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_unpublished_delivery_that_conflicts_restarts_from_the_published_branch() {
    let fx = two_installs();
    let root = &fx.main_dir;
    let branch = "Helper/dev";
    let path = "docs/server-api/api.md";
    let spec = vec!["docs/server-api".to_owned()];
    let git = gb();
    g(root, &["branch", branch]);
    write(root, path, "owner copy\n");
    let deliver = || {
        assert!(matches!(
            plumb_into_branch(&git, root, branch, &spec, "owner", &[], &None, &mut vec![]).unwrap(),
            BranchCommit::Committed { .. }
        ));
        g(root, &["rev-parse", branch])
    };
    let parked = deliver();
    write(&fx.helper_dir, path, "published copy\n");
    g(&fx.helper_dir, &["add", path]);
    g(&fx.helper_dir, &["commit", "-qm", "newer API"]);
    g(
        &fx.helper_dir,
        &["push", "-q", "origin", "HEAD:refs/heads/Helper/dev"],
    );
    g(root, &["fetch", "-q", "origin"]);
    let remote = fx.remote_rev(branch).unwrap();
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    let settle = || {
        let mut pass = new_pass(&repo, root, "Owner");
        pass.driver_ready = true;
        pass.fetched = true;
        settle_recipient(&git, &mut pass, branch, Some(&remote), &spec).unwrap();
        (pass.blocked.is_empty(), g(root, &["rev-parse", branch]))
    };

    // Somebody has the branch open: the conflict is theirs to resolve.
    let wt = fx._tmp.path().join("open");
    let w = wt.to_str().unwrap();
    g(root, &["worktree", "add", "-q", w, branch]);
    assert_eq!(settle(), (false, parked.clone()));
    g(root, &["worktree", "remove", w]);

    // A rule proposal lives nowhere but in its commit.
    let rules = vec![rp::RULE_PROPOSALS_REL_DIR.to_owned()];
    let proposal = format!("{}/debugging.helper.json", rp::RULE_PROPOSALS_REL_DIR);
    write(root, &proposal, "{}\n");
    let message = commit_message("Owner");
    let with_rule = git_sync::commit_files_onto_rev(
        &git,
        root,
        &parked,
        &[FileChange {
            rel_path: proposal.clone().into(),
            content: Some(FileContent::Bytes(b"{}\n".to_vec())),
        }],
        &format!("{}\n\n{}", message.0, message.1),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
    .unwrap()
    .unwrap();
    assert!(
        !git_bytes(&git, root, &["ls-tree", "-r", &with_rule], &rules)
            .unwrap()
            .is_empty()
    );
    g(root, &["update-ref", &local_ref(branch), &with_rule]);
    assert_eq!(settle(), (false, with_rule));

    g(root, &["update-ref", &local_ref(branch), &parked]);
    assert_eq!(settle(), (true, remote.clone()));
}

fn org_db(login: &str) -> (AppDb, Repository) {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.set_setting("github_login", login).unwrap();
    let repo = db
        .upsert_repository("Acme-Org/web", None, None, None, None, None)
        .unwrap();
    (db, repo)
}

#[test]
fn stale_merge_warning_requires_a_fresh_check_of_its_own_branch() {
    let (db, repo) = org_db("owner");
    let mut pass = new_pass(&repo, Path::new("unused"), "owner");
    let detail = r#"{"branch":"helper/dev","current":false}"#;
    db.set_shared_status_with_detail(repo.id, Some("needs_manual_merge"), Some(detail))
        .unwrap();
    let mut out = SharedOutcome::default();
    pass.note(SharedStatus::FetchFailed, "offline");
    settle_status(&db, &pass, &mut out);
    assert_eq!(
        db.get_shared_state(repo.id)
            .unwrap()
            .shared_status_detail
            .as_deref(),
        Some(detail)
    );
    pass.notes.clear();
    pass.fetched = true;
    pass.checked_merges.insert("dev".into());
    settle_status(&db, &pass, &mut out);
    assert_eq!(
        db.get_shared_state(repo.id)
            .unwrap()
            .shared_status
            .as_deref(),
        Some("needs_manual_merge")
    );
    pass.checked_merges.insert("helper/dev".into());
    settle_status(&db, &pass, &mut out);
    let state = db.get_shared_state(repo.id).unwrap();
    assert_eq!(
        (state.shared_status, state.shared_status_detail),
        (None, None)
    );
}

#[test]
fn a_pass_asks_for_admin_checks_only_when_main_is_not_the_owner() {
    let (_db, repo) = org_db("boss");
    let root = PathBuf::from("unused");
    let mut pass = new_pass(&repo, &root, "boss");
    // trusted by ownership: nothing rests on the API
    pass.ask_admin_check("Owner/web", "owner");
    assert!(pass.admin_checks.is_empty());
    // not the owner: asked once, however often and in whatever case
    pass.ask_admin_check("Acme-Org/web", "boss");
    pass.ask_admin_check("acme-org/WEB", "BOSS");
    pass.ask_admin_check("Acme-Org/web", "second-admin");
    let asked: Vec<_> = pass
        .admin_checks
        .iter()
        .map(|c| (c.repo.as_str(), c.login.as_str()))
        .collect();
    assert_eq!(
        asked,
        vec![("Acme-Org/web", "boss"), ("Acme-Org/web", "second-admin")]
    );
}

#[test]
fn preflight_refuses_a_non_owner_without_a_verification() {
    let (db, repo) = org_db("boss");
    let err = shared_mode_preflight(&db, &gb(), repo.id).unwrap_err();
    assert!(err.contains("repo owner or an administrator"), "{}", err);
    // a non-admin answer changes nothing
    ss::record_admin_verification(&db, "Acme-Org/web", "boss", false).unwrap();
    assert!(shared_mode_preflight(&db, &gb(), repo.id)
        .unwrap_err()
        .contains("repo owner or an administrator"));
    // a verified admin gets past the eligibility check (and meets the next
    // requirement, the missing local checkout)
    ss::record_admin_verification(&db, "Acme-Org/web", "boss", true).unwrap();
    let err = shared_mode_preflight(&db, &gb(), repo.id).unwrap_err();
    assert!(!err.contains("administrator"), "{}", err);
}

#[test]
fn preflight_does_not_ask_the_owner_for_a_verification() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.set_setting("github_login", "Owner").unwrap();
    let repo = db
        .upsert_repository("owner/api", None, None, None, None, None)
        .unwrap();
    let err = shared_mode_preflight(&db, &gb(), repo.id).unwrap_err();
    assert!(!err.contains("administrator"), "{}", err);
}

// ----- T-000227: an organization's repo (git, ignored) -------------------

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_org_repo_is_shared_only_through_the_admin_verification() {
    let fx = two_installs();
    fx.main_db.set_setting("github_login", "boss").unwrap();
    for (db, id) in [(&fx.main_db, fx.main_repo), (&fx.helper_db, fx.helper_repo)] {
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE repositories SET github_name = 'Acme-Org/api' WHERE id = ?1",
                [id],
            )
            .unwrap();
    }
    let boss = AdminCheck {
        repo: "Acme-Org/api".into(),
        login: "boss".into(),
    };

    // The main cannot switch sharing on until GitHub says he is an admin.
    let err = enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap_err();
    assert!(err.contains("administrator"), "{}", err);
    ss::record_admin_verification(&fx.main_db, "Acme-Org/api", "boss", true).unwrap();
    enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap();
    // His sync asks to re-verify him, and pushes the structure.
    let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
    assert_eq!(shared.admin_checks, vec![boss.clone()]);
    shared.finish(&fx.main_db, Some(&gb()));
    assert!(fx.remote_file("dev", ".sdh/project.json").is_some());

    // The helper's install does not trust the file yet, and names whom to ask.
    let probe = probe_role_less(&fx.helper_db, Some(&gb()));
    assert_eq!(probe.admin_checks, vec![boss.clone()]);
    probe.finish(&fx.helper_db, Some(&gb()));
    assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));
    let st = fx.helper_db.get_shared_state(fx.helper_repo).unwrap();
    assert_eq!(st.shared_role, None);

    // A non-admin answer changes nothing.
    ss::record_admin_verification(&fx.helper_db, "Acme-Org/api", "boss", false).unwrap();
    let probe = probe_role_less(&fx.helper_db, Some(&gb()));
    probe.finish(&fx.helper_db, Some(&gb()));
    assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));

    // Verified: the structure is trusted, the helper is a pending joiner,
    // and the check is still asked for on every sync.
    ss::record_admin_verification(&fx.helper_db, "Acme-Org/api", "boss", true).unwrap();
    let probe = probe_role_less(&fx.helper_db, Some(&gb()));
    assert_eq!(probe.admin_checks, vec![boss.clone()]);
    probe.finish(&fx.helper_db, Some(&gb()));
    let st = fx.helper_db.get_shared_state(fx.helper_repo).unwrap();
    assert_eq!(st.shared_role.as_deref(), Some("pending"));

    // Revoked: the next sync does not trust the file any more.
    ss::record_admin_verification(&fx.helper_db, "Acme-Org/api", "boss", false).unwrap();
    let out = fx.sync_helper();
    assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));
    drop(out);
}

// ----- participants activity (T-000237) --------------------------------

fn ts(s: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(s)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

#[test]
fn activity_takes_the_newest_commit_of_the_login() {
    let log = "2026-10-20T10:00:00+00:00\u{1f}helper\n\
                   2026-10-22T10:00:00+00:00\u{1f}helper\n\
                   2026-10-21T10:00:00+00:00\u{1f}helper\n";
    assert_eq!(
        latest_participant_commit(log, "helper"),
        Some(ts("2026-10-22T10:00:00Z"))
    );
}

#[test]
fn activity_ignores_commits_of_another_login_and_empty_trailers() {
    let log = "2026-10-25T10:00:00+00:00\u{1f}someone-else\n\
                   2026-10-24T10:00:00+00:00\u{1f}\n\
                   2026-10-20T10:00:00+00:00\u{1f}helper\n";
    assert_eq!(
        latest_participant_commit(log, "helper"),
        Some(ts("2026-10-20T10:00:00Z"))
    );
    assert_eq!(latest_participant_commit(log, "nobody"), None);
}

#[test]
fn activity_login_is_case_insensitive_and_handles_several_trailers() {
    let log = "2026-10-20T10:00:00+00:00\u{1f}Other,HeLPer\n";
    assert_eq!(
        latest_participant_commit(log, "helper"),
        Some(ts("2026-10-20T10:00:00Z"))
    );
}

#[test]
fn activity_converts_offsets_before_comparing() {
    // 12:00+05:00 is 07:00Z, earlier than 10:00Z.
    let log = "2026-10-20T12:00:00+05:00\u{1f}helper\n\
                   2026-10-20T10:00:00+00:00\u{1f}helper\n";
    assert_eq!(
        latest_participant_commit(log, "helper"),
        Some(ts("2026-10-20T10:00:00Z"))
    );
}

#[test]
fn activity_skips_malformed_lines_and_empty_output() {
    let log = "garbage without separator\n\
                   not-a-time\u{1f}helper\n\
                   \n\
                   2026-10-20T10:00:00+00:00\u{1f}helper\n";
    assert_eq!(
        latest_participant_commit(log, "helper"),
        Some(ts("2026-10-20T10:00:00Z"))
    );
    assert_eq!(latest_participant_commit("", "helper"), None);
}

#[test]
fn activity_over_two_refs_is_the_maximum() {
    let own = "2026-10-20T10:00:00+00:00\u{1f}helper\n";
    let dev = "2026-10-23T10:00:00+00:00\u{1f}helper\n";
    let last = latest_participant_commit(own, "helper")
        .into_iter()
        .chain(latest_participant_commit(dev, "helper"))
        .max();
    assert_eq!(last, Some(ts("2026-10-23T10:00:00Z")));
}

// ----- managed blocks -------------------------------------------------

const GITIGNORE_TMPL: &str = include_str!("../../../templates/_global/.gitignore.tmpl");
const GITATTRIBUTES_TMPL: &str = include_str!("../../../templates/_global/.gitattributes.tmpl");

#[test]
fn inoutbox_ignore_filters_only_the_shared_template_copy() {
    let keep = ".env\n*\n/docs/\n!docs/InOutBox/\ndocs/InOutBox/*/secret\nother/docs/InOutBox/";
    let template =
        format!("{keep}\n/docs/InOutBox/\ndocs/InOutBox/*\n/docs/InOutBox/**\ndocs/InOutBox\n");
    assert_eq!(gitignore_template_for(&template, false, true), template);
    assert_eq!(gitignore_template_for(&template, true, true), keep);
    assert_eq!(
        gitignore_template_for(&template, true, false),
        format!("{keep}\ndocs/superpowers/\ndocs/codex/")
    );
}

#[test]
fn gitignore_block_for_a_shared_repo_drops_exactly_the_shared_paths() {
    // A non-shared repo keeps the template, whatever the policy would be.
    assert_eq!(
        gitignore_template_for(GITIGNORE_TMPL, false, true),
        GITIGNORE_TMPL
    );
    assert_eq!(
        gitignore_template_for(GITIGNORE_TMPL, false, false),
        GITIGNORE_TMPL
    );
    let shared = gitignore_template_for(GITIGNORE_TMPL, true, true);
    for line in SHARED_UNIGNORED_LINES {
        assert!(
            GITIGNORE_TMPL.lines().any(|l| l.trim() == *line),
            "template lacks {}",
            line
        );
        assert!(
            !shared.lines().any(|l| l.trim() == *line),
            "{} must not be ignored in a shared repo",
            line
        );
    }
    for kept in [".env", "/CLAUDE.*", ".claude/", "docs/project.md"] {
        assert!(
            shared.lines().any(|l| l.trim() == kept),
            "{} must stay",
            kept
        );
    }
    // T-000243: opted out of specs, the shared render keeps ignoring the
    // folder (the template line survives the shared drop). T-000247: the
    // same gate covers the codex mirror root.
    let off = gitignore_template_for(GITIGNORE_TMPL, true, false);
    assert!(off.lines().any(|l| l.trim() == "docs/superpowers/"));
    assert!(off.lines().any(|l| l.trim() == "docs/codex/"));
    assert!(!off.lines().any(|l| l.trim() == "docs/sdh_skills/"));
}

#[test]
fn gitattributes_block_gets_merge_sdh_only_when_shared() {
    assert_eq!(
        gitattributes_template_for(GITATTRIBUTES_TMPL, false),
        GITATTRIBUTES_TMPL
    );
    let shared = gitattributes_template_for(GITATTRIBUTES_TMPL, true);
    for line in SHARED_ATTRIBUTE_LINES {
        assert!(shared.lines().any(|l| l == *line), "{}", line);
    }
    assert!(shared.contains("* text=auto eol=lf"));
}

#[test]
fn rendered_gitignore_block_is_stable_on_rewrite() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tpl = gitignore_template_for(GITIGNORE_TMPL, true, true);
    assert!(crate::sync::sync_gitignore_section(&tpl, tmp.path()).unwrap());
    let first = fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert!(!first.contains("docs/todo.md"));
    // T-000247: the codex line left the shared render too (flag on).
    assert!(!first.contains("docs/codex/"));
    // The other install renders the same text: nothing is rewritten.
    assert!(!crate::sync::sync_gitignore_section(&tpl, tmp.path()).unwrap());
    assert_eq!(
        first,
        fs::read_to_string(tmp.path().join(".gitignore")).unwrap()
    );
}

// ----- T-000243: the specs policy in the managed render -------------------

/// Off must guarantee the ignore even when the custom (or empty) template
/// lacks the line; on with an empty template must not leave a stale managed
/// ignore rule behind. The user's own block is preserved throughout.
#[test]
fn off_render_ensures_the_specs_ignore_with_custom_and_empty_templates() {
    // A custom template without the lines: the off render carries both
    // gated folders anyway (T-000247).
    let custom = gitignore_template_for("target\nnode_modules\n", true, false);
    assert!(custom.lines().any(|l| l.trim() == "docs/superpowers/"));
    assert!(custom.lines().any(|l| l.trim() == "docs/codex/"));
    // An empty template: the managed render is exactly the ensured rules.
    assert_eq!(
        gitignore_template_for("", true, false),
        "docs/superpowers/\ndocs/codex/"
    );
    // On with an empty template renders nothing at all.
    assert_eq!(gitignore_template_for("", true, true), "");
    // A non-shared repo is untouched, whatever the policy.
    assert_eq!(gitignore_template_for("", false, false), "");

    // The whole on/off/on cycle over a user .gitignore: the managed state
    // follows the flag every time and the user's lines survive.
    let tmp = tempfile::TempDir::new().unwrap();
    fs::write(tmp.path().join(".gitignore"), "# mine\n*.log\n").unwrap();
    let on = gitignore_template_for(GITIGNORE_TMPL, true, true);
    let off = gitignore_template_for(GITIGNORE_TMPL, true, false);
    assert!(crate::sync::sync_gitignore_section(&on, tmp.path()).unwrap());
    let text_on = fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert!(!text_on.contains("docs/superpowers/"));
    assert!(text_on.contains("# mine") && text_on.contains("*.log"));

    assert!(crate::sync::sync_gitignore_section(&off, tmp.path()).unwrap());
    let text_off = fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert_eq!(
        text_off.matches("docs/superpowers/").count(),
        1,
        "off keeps exactly one ignore of the folder:\n{}",
        text_off
    );
    assert!(text_off.contains("# mine") && text_off.contains("*.log"));
    // Re-rendering the same policy is idempotent.
    assert!(!crate::sync::sync_gitignore_section(&off, tmp.path()).unwrap());

    assert!(crate::sync::sync_gitignore_section(&on, tmp.path()).unwrap());
    let back_on = fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert!(!back_on.contains("docs/superpowers/"));
    assert!(back_on.contains("# mine") && back_on.contains("*.log"));
}

/// The empty-template corner of the same contract: a managed block written
/// by an off render is removed when the policy turns on and the custom
/// template renders nothing — off → on must not keep the stale rule.
#[test]
fn an_empty_template_does_not_keep_a_stale_managed_specs_rule() {
    let tmp = tempfile::TempDir::new().unwrap();
    // off: the ensured rule lands in the managed block
    assert!(crate::sync::sync_gitignore_section(
        &gitignore_template_for("", true, false),
        tmp.path()
    )
    .unwrap());
    assert_eq!(
            fs::read_to_string(tmp.path().join(".gitignore")).unwrap(),
            "# --- solo-dev-hub:begin ---\ndocs/superpowers/\ndocs/codex/\n# --- solo-dev-hub:end ---\n"
        );
    // on with the same empty template: the block is gone, not kept
    assert!(crate::sync::sync_gitignore_section(
        &gitignore_template_for("", true, true),
        tmp.path()
    )
    .unwrap());
    assert_eq!(
        fs::read_to_string(tmp.path().join(".gitignore")).unwrap(),
        ""
    );
    // and an absent file stays absent
    let fresh = tempfile::TempDir::new().unwrap();
    assert!(!crate::sync::sync_gitignore_section(
        &gitignore_template_for("", true, true),
        fresh.path()
    )
    .unwrap());
    assert!(!fresh.path().join(".gitignore").exists());
}

/// The setter's authority: the owner and a verified administrator may flip
/// the flag; a contributor, a pending helper and an unknown login are
/// refused — the same trust rule as enabling sharing. T-000243 review: the
/// ROLE is refused before the CAPABILITY, so even a verified administrator
/// of the organization cannot flip the policy of a repo this install
/// participates in as a contributor / pending helper.
#[test]
fn the_specs_switch_is_stored_for_the_owner_or_a_verified_admin_only() {
    // The owner of the repo.
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.set_setting("github_login", "Owner").unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    set_repo_share_specs(&db, repo.id, false).unwrap();
    assert!(!db.get_shared_state(repo.id).unwrap().share_specs);
    set_repo_share_specs(&db, repo.id, true).unwrap();
    assert!(db.get_shared_state(repo.id).unwrap().share_specs);

    // A verified administrator of an organization's repo may too.
    let (org_db, org_repo) = org_db("boss");
    let err = set_repo_share_specs(&org_db, org_repo.id, false).unwrap_err();
    assert!(err.contains("repo owner or an administrator"), "{}", err);
    ss::record_admin_verification(&org_db, "Acme-Org/web", "boss", true).unwrap();
    set_repo_share_specs(&org_db, org_repo.id, false).unwrap();
    assert!(!org_db.get_shared_state(org_repo.id).unwrap().share_specs);

    // T-000243 review: the same verified administrator is refused while
    // this install's ROLE in that repo is contributor or pending — the
    // capability alone is not the contract, and the role is checked first.
    // (The stored value is false by now, so a refused `true` proves that
    // nothing was written.)
    for role in ["contributor", "pending"] {
        org_db.set_shared_role(org_repo.id, Some(role)).unwrap();
        let err = set_repo_share_specs(&org_db, org_repo.id, true).unwrap_err();
        assert!(err.contains("participates in Acme-Org/web as a"), "{}", err);
        assert!(!org_db.get_shared_state(org_repo.id).unwrap().share_specs);
    }
    // Back on the owner's side of the role, the same admin may set it.
    org_db.set_shared_role(org_repo.id, Some("main")).unwrap();
    set_repo_share_specs(&org_db, org_repo.id, false).unwrap();
    assert!(!org_db.get_shared_state(org_repo.id).unwrap().share_specs);

    // A contributor (a helper on somebody else's repo) and a pending
    // helper are refused; nothing is stored either way.
    let helper = AppDb::new(PathBuf::from(":memory:")).unwrap();
    helper.set_setting("github_login", "helper").unwrap();
    helper
        .upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let hrepo = helper.get_repository_by_name("Owner/api").unwrap();
    helper
        .set_shared_role(hrepo.id, Some("contributor"))
        .unwrap();
    assert!(set_repo_share_specs(&helper, hrepo.id, false).is_err());
    helper.set_shared_role(hrepo.id, Some("pending")).unwrap();
    assert!(set_repo_share_specs(&helper, hrepo.id, true).is_err());
    assert!(helper.get_shared_state(hrepo.id).unwrap().share_specs);

    // An unknown login is refused before anything is checked.
    let no_login = AppDb::new(PathBuf::from(":memory:")).unwrap();
    no_login
        .upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let nrepo = no_login.get_repository_by_name("Owner/api").unwrap();
    let err = set_repo_share_specs(&no_login, nrepo.id, false).unwrap_err();
    assert!(err.contains("unknown"), "{}", err);
    // A repo without a GitHub name has no specs policy at all.
    no_login.set_setting("github_login", "Owner").unwrap();
    no_login
        .upsert_repository("local-only", None, None, None, None, None)
        .unwrap();
    let local = no_login.get_repository_by_name("local-only").unwrap();
    assert!(set_repo_share_specs(&no_login, local.id, false).is_err());
}

/// `effective_share_specs`: the owner's own stored setting wins on the
/// owner's install; a helper's install takes the owner's published flag
/// for THIS repo from the validated structure, defaulting to on. A
/// structure that IS present but unusable is an error (see the test below),
/// never a silent `on`.
#[test]
fn effective_specs_follow_the_owner_db_on_main_and_the_structure_on_helpers() {
    // Owner: its own DB row, even when the (stale) structure says else.
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.set_setting("github_login", "Owner").unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    db.set_shared_mode(repo.id, true).unwrap();
    db.set_shared_role(repo.id, Some("main")).unwrap();
    let mut st = sample_structure();
    st.repos[0].share_specs = Some(true);
    assert!(effective_share_specs(&db, &repo, Some(&st)).unwrap());
    db.set_repo_share_specs(repo.id, false).unwrap();
    assert!(!effective_share_specs(&db, &repo, Some(&st)).unwrap());

    // Helper: the flag comes from the structure, per repo; a repo the
    // structure does not list means the default on.
    let helper = AppDb::new(PathBuf::from(":memory:")).unwrap();
    helper.set_setting("github_login", "helper").unwrap();
    helper
        .upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let hrepo = helper.get_repository_by_name("Owner/api").unwrap();
    helper
        .set_shared_role(hrepo.id, Some("contributor"))
        .unwrap();
    // The helper's own DB is irrelevant — even an explicit local off.
    helper.set_repo_share_specs(hrepo.id, false).unwrap();
    let mut on_struct = sample_structure();
    on_struct.repos[0].share_specs = Some(true);
    assert!(effective_share_specs(&helper, &hrepo, Some(&on_struct)).unwrap());
    let mut off_struct = sample_structure();
    off_struct.repos[0].share_specs = Some(false);
    assert!(!effective_share_specs(&helper, &hrepo, Some(&off_struct)).unwrap());
    let mut legacy = sample_structure();
    legacy.repos[0].share_specs = None; // legacy structure: default on
    assert!(effective_share_specs(&helper, &hrepo, Some(&legacy)).unwrap());
    // No structure at all: the default on.
    assert!(effective_share_specs(&helper, &hrepo, None).unwrap());
}

/// T-000243 review: a work-tree structure that IS present but cannot be
/// used (malformed JSON, a wrong field type) is an error — the callers
/// block the render / commit on it instead of guessing `on`, which would
/// publish specs nobody opted in to. An absent file keeps the default on.
#[test]
fn an_unreadable_worktree_structure_is_an_error_not_a_silent_on() {
    let helper = AppDb::new(PathBuf::from(":memory:")).unwrap();
    helper.set_setting("github_login", "helper").unwrap();
    helper
        .upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let hrepo = helper.get_repository_by_name("Owner/api").unwrap();
    helper
        .set_shared_role(hrepo.id, Some("contributor"))
        .unwrap();
    let dir = tempfile::TempDir::new().unwrap();
    helper
        .set_repo_local_path(hrepo.id, Some(dir.path().to_str().unwrap()))
        .unwrap();
    // The row is re-read: the policy resolver looks at the repo's own
    // `local_path`, which was empty when the row above was fetched.
    let hrepo = helper.get_repository_by_name("Owner/api").unwrap();
    // No file at all: the legacy default on.
    assert!(effective_share_specs(&helper, &hrepo, None).unwrap());
    // Malformed JSON in the trusted place: an error.
    write(dir.path(), ".sdh/project.json", "{ not json");
    let err = effective_share_specs(&helper, &hrepo, None).unwrap_err();
    assert!(err.contains("invalid JSON"), "{}", err);
    // A wrong field type is the same refusal, not a fallback (the spec:
    // «неверный тип — ошибка, не fallback on»).
    write(
        dir.path(),
        ".sdh/project.json",
        "{\"format\":1,\"project\":{\"name\":\"Acme\",\"type\":\"standard\"},\
             \"main\":{\"login\":\"Owner\",\"dev_branch\":\"dev\"},\
             \"repos\":[{\"github\":\"Owner/api\",\"role\":\"server\",\
             \"share_specs\":\"yes\"}],\"microservices\":[],\"participants\":[]}",
    );
    let err = effective_share_specs(&helper, &hrepo, None).unwrap_err();
    assert!(err.contains("invalid JSON"), "{}", err);
    // T-000243 review (second pass): an explicit `null` is a wrong type,
    // not "absent" — the default-on is granted only to a MISSING field,
    // so this must be the same refusal, never a silent on.
    write(
        dir.path(),
        ".sdh/project.json",
        "{\"format\":1,\"project\":{\"name\":\"Acme\",\"type\":\"standard\"},\
             \"main\":{\"login\":\"Owner\",\"dev_branch\":\"dev\"},\
             \"repos\":[{\"github\":\"Owner/api\",\"role\":\"server\",\
             \"share_specs\":null}],\"microservices\":[],\"participants\":[]}",
    );
    let err = effective_share_specs(&helper, &hrepo, None).unwrap_err();
    assert!(err.contains("share_specs"), "{}", err);
    assert!(err.contains("null"), "{}", err);
    // And an untrusted source (a main this install cannot verify) is not a
    // policy either: still an error, never `on`.
    write(
        dir.path(),
        ".sdh/project.json",
        "{\"format\":1,\"project\":{\"name\":\"Acme\",\"type\":\"standard\"},\
             \"main\":{\"login\":\"stranger\",\"dev_branch\":\"dev\"},\
             \"repos\":[{\"github\":\"Owner/api\",\"role\":\"server\",\"share_specs\":true}],\
             \"microservices\":[],\"participants\":[]}",
    );
    let err = effective_share_specs(&helper, &hrepo, None).unwrap_err();
    assert!(err.contains("stranger"), "{}", err);
}

// ----- T-000243 review: the setter cannot interleave with phase B ---------

/// The per-repo policy guard really excludes: while a sync's policy section
/// holds it, `set_repo_share_specs` (a Tauri command on another thread) is
/// not answered, and it completes as soon as the section is over. This is
/// the lock the two interleavings below rely on.
#[test]
fn the_specs_setter_waits_for_the_syncs_policy_section() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.set_setting("github_login", "Owner").unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    db.set_shared_mode(repo.id, true).unwrap();
    let guard = specs_policy_guard(repo.id);
    let held = guard.lock().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            let _ = tx.send(set_repo_share_specs(&db, repo.id, false));
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "the setter must not be acknowledged while the policy section runs"
        );
        drop(held);
        assert!(rx.recv_timeout(Duration::from_secs(30)).is_ok());
    });
    assert!(!db.get_shared_state(repo.id).unwrap().share_specs);
}

/// Interleaving (a) — the setter arrives while phase B is already inside
/// its policy section: the guard forces one of the two orders, so the pass
/// that resolved `on` commits the WHOLE policy coherently (the spec travels,
/// the structure publishes on) and only then is the off acknowledged. No
/// half-applied state is ever observable.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_specs_toggle_mid_phase_b_commits_the_old_policy_then_persists_off() {
    let fx = two_installs();
    fx.make_participant();
    write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
    install_phase_b_policy_probe(fx.main_repo, &fx.main_dir, entered_tx, release_rx);

    let out = std::thread::scope(|s| {
        // Phase B of the sync runs here; inside its policy section it hands
        // the repo id over and waits for the release.
        let sync = s.spawn(|| fx.sync_main());
        let in_section = entered_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("phase B never entered its policy section (the probe did not fire)");
        assert_eq!(in_section, fx.main_repo);
        // The OFF setter starts while phase B is inside the section: the
        // guard is held, so it cannot be acknowledged until the section
        // (structure publish, pathspec commits) is over.
        let setter = s.spawn(|| set_repo_share_specs(&fx.main_db, fx.main_repo, false));
        release_tx.send(1).unwrap();
        let out = sync.join().unwrap();
        assert!(
            setter.join().unwrap().is_ok(),
            "the setter must finish right after the policy section"
        );
        out
    });
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    // The whole ON policy of that pass landed ...
    assert!(fx
        .remote_file("dev", "docs/superpowers/specs/x.md")
        .is_some());
    assert!(fx
        .remote_file("dev", ".sdh/project.json")
        .unwrap()
        .contains("\"share_specs\": true"));
    // ... and the off is persisted after it: one coherent order, no
    // half-on pass and no half-off commit.
    assert!(
        !fx.main_db
            .get_shared_state(fx.main_repo)
            .unwrap()
            .share_specs
    );
    // The next pass follows the new flag alone.
    fx.sync_main();
    write(&fx.main_dir, "docs/superpowers/specs/after.md", "# after\n");
    fx.sync_main();
    assert_eq!(
        fx.remote_file("dev", "docs/superpowers/specs/after.md"),
        None,
        "after the off, a new spec must not travel"
    );
    assert!(fx
        .remote_file("dev", "docs/superpowers/specs/x.md")
        .is_some());
}

/// Interleaving (b) — the setter completes first: every policy-sensitive
/// step of the sync that follows sees the new flag, so a spec that exists
/// already stays local and nothing is published with the old `on`.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_specs_toggle_before_phase_b_is_seen_by_the_whole_pass() {
    let fx = two_installs();
    fx.make_participant();
    write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
    // No warning note: this repo is already shared, but its `.gitignore`
    // carries no user rule that hides the folder.
    assert!(set_repo_share_specs(&fx.main_db, fx.main_repo, false)
        .unwrap()
        .is_none());
    let out = fx.sync_main();
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    assert_eq!(fx.remote_file("dev", "docs/superpowers/specs/x.md"), None);
    // The published structure carries the off the helper will accept.
    assert!(fx
        .remote_file("dev", ".sdh/project.json")
        .unwrap()
        .contains("\"share_specs\": false"));
}

/// T-000243 review (second pass): `approve_join_request` and
/// `enable_shared_mode` also write the policy-bearing structure, so they
/// take the same per-repo guard as phase B and the specs setter. The
/// deterministic order (the probe parks phase B inside its policy
/// section): phase B (still ON, without the new participant) → the
/// approval (adds `helper2`) → the OFF setter → one more sync. Whatever
/// order the queued writers wake in, nothing COMMITTED after the OFF save
/// says on again, and the approval is never clobbered by phase B's stale
/// structure snapshot. Without the guard the approval ran to completion
/// DURING the parked section and phase B's rebuild (from the phase-A
/// snapshot) silently dropped the new participant — the blocking
/// assertions below fail without it.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_approval_and_a_specs_toggle_never_publish_a_stale_on_structure() {
    let fx = two_installs();
    fx.make_participant();
    // A second helper asks to join; the request waits in the owner's tree.
    write(
        &fx.main_dir,
        ".sdh/requests/helper2.json",
        "{\"login\":\"helper2\",\"branch\":\"helper2-dev\"}\n",
    );

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
    install_phase_b_policy_probe(fx.main_repo, &fx.main_dir, entered_tx, release_rx);
    let (ap_tx, ap_rx) = std::sync::mpsc::channel();
    let (en_tx, en_rx) = std::sync::mpsc::channel();

    std::thread::scope(|s| {
        let sync = s.spawn(|| fx.sync_main());
        let in_section = entered_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("phase B never entered its policy section (the probe did not fire)");
        assert_eq!(in_section, fx.main_repo);
        // Both structure writers queue on the guard phase B holds.
        s.spawn(|| {
            let _ = ap_tx.send(approve_join_request(
                &fx.main_db,
                Some(&gb()),
                fx.main_repo,
                "helper2",
            ));
        });
        s.spawn(|| {
            let _ = en_tx.send(enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false));
        });
        assert!(
            ap_rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "the approval must wait for the per-repo policy guard"
        );
        assert!(
            en_rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "enable must wait for the per-repo policy guard"
        );
        release_tx.send(1).unwrap();
        let out = sync.join().unwrap();
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(
            ap_rx.recv_timeout(Duration::from_secs(60)).unwrap().is_ok(),
            "the approval must finish right after the policy section"
        );
        assert!(
            en_rx.recv_timeout(Duration::from_secs(60)).unwrap().is_ok(),
            "enable must finish right after the policy section"
        );
    });
    // The OFF save happens after the guarded writers: whatever they wrote,
    // the next pass publishes the new policy coherently — a stale ON
    // structure is never committed after the save.
    assert!(set_repo_share_specs(&fx.main_db, fx.main_repo, false)
        .unwrap()
        .is_none());
    let out = fx.sync_main();
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
    assert!(
        published.contains("\"share_specs\": false"),
        "the structure committed after the OFF save must be off:\n{}",
        published
    );
    assert!(
        published.contains("helper2"),
        "the approval must survive the interleaving:\n{}",
        published
    );
}

/// T-000243 review (third pass), ordering (a): phase A captures the pass;
/// the approval — a writer of the policy-bearing structure — completes
/// BETWEEN the phases (it takes the same per-repo guard, but only for its
/// own run; phase B is driven directly here, `run_phase_a` then `finish`).
/// Phase B used to rebuild the structure from the phase-A snapshot and
/// re-publish it, silently dropping the participant the approval added;
/// under the revalidation it re-reads the work-tree file the approval
/// wrote and publishes the approval instead.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_approval_between_phase_a_and_phase_b_survives_phase_b() {
    let fx = two_installs();
    fx.make_participant();
    // A second helper asks to join; the request waits in the owner's tree.
    write(
        &fx.main_dir,
        ".sdh/requests/helper2.json",
        "{\"login\":\"helper2\",\"branch\":\"helper2-dev\"}\n",
    );

    // Phase A runs to completion and captures the OLD participant list.
    let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
    // The approval lands between the phases.
    approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper2").unwrap();
    let approved = fs::read_to_string(fx.main_dir.join(".sdh/project.json")).unwrap_or_default();
    assert!(approved.contains("helper2"), "{}", approved);

    // The deferred phase B publishes the approval, never clobbers it.
    let out = shared.finish(&fx.main_db, Some(&gb()));
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
    assert!(
        published.contains("helper2"),
        "the approval must survive phase B:\n{}",
        published
    );
    // and the request file of the approved participant stays gone
    assert!(!fx.main_dir.join(".sdh/requests/helper2.json").exists());
}

/// T-000254: the approval publishes itself — the participant lands on
/// `origin/<dev>` and its request file is pruned WITHOUT a follow-up sync.
/// The pre-T-000254 contract ("the next sync commits it") let an approval
/// sit local indefinitely once auto-sync was off — DmLab2026's live case.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_approval_publishes_without_waiting_for_a_sync() {
    let fx = two_installs();
    fx.enable_main();
    fx.sync_helper(); // pending: the request lands in origin/dev
    fx.sync_main(); // the request arrives locally

    let res = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
    assert!(res.published, "{:?}", res.note);
    let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
    assert!(
        published.contains("helper"),
        "the approval must be on origin/dev already:\n{}",
        published
    );
    assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
    // The work tree holds no uncommitted `.sdh/` residue either.
    assert_eq!(
        g(
            &fx.main_dir,
            &[
                "status",
                "--porcelain",
                "--",
                ".sdh/project.json",
                ".sdh/requests"
            ]
        ),
        ""
    );
    // …and the helper's next sync still completes the join, unchanged.
    fx.sync_helper();
    fx.catch_up_main();
    assert_eq!(fx.helper_status(), None, "{:?}", fx.helper_status());
}

/// T-000254: a dev branch behind `origin/<dev>` is fast-forwarded before
/// the approval commits on top — the exact live case (the owner's dev was
/// three sync commits behind and a naive push would have been refused).
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_approval_fast_forwards_a_dev_behind_origin() {
    let fx = two_installs();
    fx.enable_main();
    fx.sync_helper();
    fx.sync_main();
    // A foreign commit lands on origin/dev that the owner's install lacks —
    // plumbed straight onto the remote (checking dev out in the helper
    // clone would trip over its untracked .sdh files).
    foreign_commit_on(&fx.main_dir, "refs/heads/foreign-tip", "origin/dev");
    g(&fx.main_dir, &["push", "-q", "origin", "foreign-tip:dev"]);
    g(&fx.main_dir, &["branch", "-q", "-D", "foreign-tip"]);
    assert!(
        g(&fx.main_dir, &["rev-parse", "dev"]) != fx.remote_rev("dev").unwrap(),
        "main's dev must be behind"
    );

    let res = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
    assert!(res.published, "{:?}", res.note);
    let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
    assert!(published.contains("helper"), "{}", published);
    assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
    // The local tip carried the foreign commit up, then the approval.
    assert_eq!(
        g(&fx.main_dir, &["rev-parse", "dev"]),
        fx.remote_rev("dev").unwrap()
    );
}

/// T-000254: a truly diverged dev defers publishing to the next sync —
/// `published=false` + a `push_failed` status — and the sync's own merge
/// pass (T-000248) then carries the approval to origin.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_approval_on_a_diverged_dev_defers_to_the_next_sync() {
    let fx = two_installs();
    fx.enable_main();
    fx.sync_helper();
    fx.sync_main();
    // A foreign commit on origin/dev + a local commit on dev = diverged.
    foreign_commit_on(&fx.main_dir, "refs/heads/foreign-tip", "origin/dev");
    g(&fx.main_dir, &["push", "-q", "origin", "foreign-tip:dev"]);
    g(&fx.main_dir, &["branch", "-q", "-D", "foreign-tip"]);
    write(&fx.main_dir, "docs/scratch2.txt", "local\n");
    g(&fx.main_dir, &["add", "docs/scratch2.txt"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "local"]);

    let res = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
    assert!(!res.published, "a diverged dev must not publish");
    assert!(
        res.note.as_deref().is_some_and(|n| n.contains("diverged")),
        "{:?}",
        res.note
    );
    assert_eq!(fx.main_status().as_deref(), Some("push_failed"));
    // The approval itself stands locally; origin still holds the request.
    let local = fs::read_to_string(fx.main_dir.join(".sdh/project.json")).unwrap();
    assert!(local.contains("helper"), "{}", local);
    assert!(fx.remote_file("dev", ".sdh/requests/helper.json").is_some());

    // The next syncs merge the divergence and carry the approval out —
    // the first pass commits the dirty `.sdh/` the approval left, a later
    // one merges and pushes.
    for _ in 0..3 {
        fx.sync_main();
    }
    let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
    assert!(published.contains("helper"), "{}", published);
    assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
}

/// T-000254: dev checked out nowhere here — the approval commits by
/// plumbing (`commit_files_to_branch`, the `disable_shared_mode` path)
/// and pushes all the same.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_approval_publishes_when_dev_is_checked_out_elsewhere() {
    let fx = two_installs();
    fx.enable_main();
    fx.sync_helper();
    fx.sync_main();
    g(&fx.main_dir, &["checkout", "-q", "-b", "side"]);

    let res = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
    assert!(res.published, "{:?}", res.note);
    let published = fx.remote_file("dev", ".sdh/project.json").unwrap();
    assert!(published.contains("helper"), "{}", published);
    assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
}

/// T-000243 review (third pass), ordering (b): `disable_shared_mode`
/// completes between the phases — the deletion of `.sdh/` is committed
/// and pushed and the database flipped. The deferred phase-B pass of the
/// run that captured the repo while sharing was on must NOT re-publish
/// `.sdh/project.json` (the stale Main pass used to rebuild and commit
/// the structure right over the deletion) — the revalidation cancels its
/// whole policy section.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_disable_between_phase_a_and_phase_b_cancels_the_deferred_pass() {
    let fx = two_installs();
    fx.make_participant();

    let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
    // Sharing is switched off between the phases.
    disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(!fx.main_dir.join(".sdh/project.json").exists());
    assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);

    // The deferred phase B of the pass captured while sharing was on.
    let out = shared.finish(&fx.main_db, Some(&gb()));
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    assert!(
        !fx.main_dir.join(".sdh/project.json").exists(),
        "phase B must not resurrect the structure after the switch-off"
    );
    assert_eq!(
        fx.remote_file("dev", ".sdh/project.json"),
        None,
        "the deletion must stand on origin/dev"
    );
    assert!(
        !fx.main_db
            .get_shared_state(fx.main_repo)
            .unwrap()
            .shared_mode
    );
    // and the repo settled no status from the cancelled pass
    assert_eq!(fx.main_status(), None);
}

/// T-000243 review (fourth pass): two SharedSyncs of the SAME helper
/// install race. Pass A captures the ON structure in phase A; the owner
/// then publishes OFF and pass B accepts it whole; A resumes — its
/// phase-B revalidation must discover the NEWER authoritative structure
/// instead of committing with the stale ON snapshot, and the render must
/// resolve the same fresh policy.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_stale_helper_pass_follows_the_newer_authoritative_policy() {
    let fx = two_installs();
    fx.make_participant();
    let git = gb();
    // A spec the helper could publish if its stale ON snapshot were used.
    write(&fx.helper_dir, "docs/superpowers/specs/x.md", "# x\n");
    // Pass A: phase A only — the ON structure is captured.
    let project = fx
        .helper_db
        .list_all_repos()
        .unwrap()
        .into_iter()
        .find_map(|r| r.project_id);
    let shared_a = run_phase_a(&fx.helper_db, Some(&git), project);
    // The owner turns specs OFF and publishes it; pass B accepts it.
    fx.main_db
        .set_repo_share_specs(fx.main_repo, false)
        .unwrap();
    fx.sync_main();
    fx.sync_helper();
    // And THIS sync's render — the one holding the stale ON snapshot —
    // resolves the same fresh policy: a helper's answer is always
    // authoritative discovery, never the phase-A structure.
    let repo = fx.helper_db.get_repository(fx.helper_repo).unwrap();
    let state = shared_a
        .render_state_of(&fx.helper_db, Some(&git), &repo)
        .unwrap();
    assert!(
        !effective_share_specs(&fx.helper_db, &repo, state.as_ref()).unwrap(),
        "the render must resolve the newer OFF, not the phase-A ON"
    );
    // Pass A resumes: phase B must see OFF — no specs commit of its own.
    let out_a = shared_a.finish(&fx.helper_db, Some(&git));
    assert!(out_a.issues.is_empty(), "{:?}", out_a.issues);
    assert_eq!(
        fx.remote_file("helper-dev", "docs/superpowers/specs/x.md"),
        None,
        "the stale ON pass must not publish the helper's spec"
    );
    assert_eq!(fx.remote_file("dev", "docs/superpowers/specs/x.md"), None);
}

/// T-000243 review (fourth pass): without a git binary a HELPER's specs
/// policy cannot be discovered — `render_structure_opt` refuses instead
/// of letting a possibly stale work-tree copy answer. The owner's own
/// policy needs no discovery and still resolves.
#[test]
fn render_structure_opt_refuses_a_helper_without_git() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.set_setting("github_login", "helper").unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    db.set_shared_role(repo.id, Some("contributor")).unwrap();
    let err = render_structure_opt(&db, None, &repo).unwrap_err();
    assert!(err.contains("git is unavailable"), "{}", err);
    // The owner side answers from its own row — no git needed.
    db.set_shared_role(repo.id, Some("main")).unwrap();
    db.set_shared_mode(repo.id, true).unwrap();
    assert!(render_structure_opt(&db, None, &repo).unwrap().is_none());
}

/// T-000243 review (fourth pass): a pass phase A REFUSED never entered
/// phase B (`role` is `None`), so `finish` used to settle its stale
/// untrusted status even after a disable that completed between the
/// phases had already owned the repo's state. The settlement now happens
/// under the same guard and only while the lifecycle the pass was sealed
/// under is still current — the disable moved it, so the pass is stale.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_disable_between_the_phases_keeps_the_disabled_status() {
    let fx = two_installs();
    fx.make_participant();
    // The owner's structure turns unusable: phase A refuses the pass.
    write(&fx.main_dir, ".sdh/project.json", "{ not json");
    let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
    // Sharing is switched off between the phases.
    disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(
        !fx.main_db
            .get_shared_state(fx.main_repo)
            .unwrap()
            .shared_mode
    );
    let _out = shared.finish(&fx.main_db, Some(&gb()));
    assert_eq!(
        fx.main_db
            .get_shared_state(fx.main_repo)
            .unwrap()
            .shared_status,
        None,
        "the disabled repo's status belongs to the disable, not the stale pass"
    );
}

/// T-000243 review (sixth pass): a FAILED disable followed by a
/// re-enable is a lifecycle ROUND TRIP — the state fields end where
/// they started, which a state snapshot cannot see. The generation
/// can: the pass sealed before the disable must not settle over the
/// `push_failed` the disable left behind.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_disable_reenable_round_trip_still_makes_the_pass_stale() {
    let fx = two_installs();
    fx.enable_main();
    let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
    // The disable cannot push: it flips the state AND leaves push_failed.
    let hook = block_pushes_to(&fx, "refs/heads/dev");
    let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(!res.pushed, "{:?}", res);
    assert_eq!(fx.main_status().as_deref(), Some("push_failed"));
    // Sharing is switched back on before the stale pass finishes: mode
    // and role return to exactly what the pass was created under.
    enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap();
    fs::remove_file(&hook).unwrap();
    let _out = shared.finish(&fx.main_db, Some(&gb()));
    assert_eq!(
        fx.main_status().as_deref(),
        Some("push_failed"),
        "the round-tripped lifecycle must still count as moved"
    );
}

/// T-000243 review (sixth pass): a successful disable retry clears the
/// `disabling` marker and the status; an OLDER retry pass that failed
/// before the clear must not settle its obsolete `push_failed` back.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_successful_retry_supersedes_an_older_retry_failure() {
    let fx = two_installs();
    fx.enable_main();
    let hook = block_pushes_to(&fx, "refs/heads/dev");
    let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(!res.pushed, "{:?}", res);
    // Pass A: phase A only — its retry of the pending deletion fails
    // again while the hook still blocks pushes.
    let shared_a = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
    // A second sync's retry succeeds before pass A finishes.
    fs::remove_file(&hook).unwrap();
    fx.sync_main();
    assert_eq!(fx.main_status(), None);
    // Pass A resumes: its PushFailed note is obsolete — the deletion
    // already reached origin and the marker is gone.
    let _out = shared_a.finish(&fx.main_db, Some(&gb()));
    assert_eq!(
        fx.main_status(),
        None,
        "the superseded retry failure must not be restored"
    );
}

/// T-000243 review (eleventh pass): the retry's fetch is its last
/// read-only step — a re-enable landing while it runs must stop the
/// retry BEFORE the first mutation (no branch refresh, no deletion
/// commit, no push), not merely before the marker cleanup. The probe
/// parks the retry in exactly that window.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_reenable_during_the_retry_fetch_stops_it_before_any_mutation() {
    let fx = two_installs();
    fx.enable_main();
    // The disable cannot push: the `.sdh/` deletion stays pending.
    let hook = block_pushes_to(&fx, "refs/heads/dev");
    let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(!res.pushed, "{:?}", res);
    assert!(ss::read_shared_import(&fx.main_db, fx.main_repo)
        .disabling
        .is_some());
    let head_before = g(&fx.main_dir, &["rev-parse", "HEAD"]);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
    install_retry_post_fetch_probe(fx.main_repo, &fx.main_dir, entered_tx, release_rx);

    let out = std::thread::scope(|s| {
        // Phase A reaches the pending-disable retry; inside its
        // post-fetch window it hands the repo id over and waits.
        let sync = s.spawn(|| run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id)));
        let in_window = entered_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the retry never reached its post-fetch window");
        assert_eq!(in_window, fx.main_repo);
        // The re-enable lands while the retry is between fetch and the
        // guard: it bumps the lifecycle generation and clears the
        // pending-disable marker.
        enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap();
        release_tx.send(1).unwrap();
        sync.join().unwrap()
    });
    fs::remove_file(&hook).unwrap();
    assert!(
        out.passes.is_empty(),
        "the obsolete retry must not even produce a pass, got {:?}",
        out.passes.len()
    );

    // The stale retry mutated NOTHING: no local deletion commit, the
    // structure is still tracked locally and still on origin.
    assert_eq!(
        g(&fx.main_dir, &["rev-parse", "HEAD"]),
        head_before,
        "the obsolete retry must not commit the `.sdh/` deletion"
    );
    assert!(fx.main_dir.join(".sdh/project.json").is_file());
    assert!(fx.remote_file("dev", ".sdh/project.json").is_some());
    // And it settled no status of its own: the repo is shared again.
    assert!(
        fx.main_db
            .get_shared_state(fx.main_repo)
            .unwrap()
            .shared_mode
    );
}

/// T-000243 review (twelfth pass): phase A's branch section may
/// `reset_to_origin` a non-current branch — rolling it back over a
/// disable's unpushed deletion commit if the disable lands between the
/// pass's fetch and its ref updates. The section now runs under the
/// policy guard gated on the pass's generation: a lifecycle that moved
/// meanwhile makes every mutation obsolete BEFORE the first ref update.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_phase_a_reset_cannot_roll_back_an_in_flight_disable() {
    let fx = two_installs();
    fx.enable_main();
    // A feature branch is checked out: `dev` stays a non-current ref —
    // exactly the branch the phase-A reset path may move.
    g(&fx.main_dir, &["checkout", "-q", "-b", "feature"]);
    // The disable's push is refused, so its `.sdh/` deletion on `dev`
    // stays pending behind the marker.
    let hook = block_pushes_to(&fx, "refs/heads/dev");

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
    install_after_fetch_probe(fx.main_repo, &fx.main_dir, entered_tx, release_rx);

    let mut deletion = String::new();
    std::thread::scope(|s| {
        // Phase A runs to `after_fetch` and parks before its guarded
        // branch section. `_release` frees the worker even when an
        // assertion below panics — `thread::scope` would otherwise
        // wait forever on a still-parked worker (T-000243 review,
        // fifteenth pass).
        let _release = ReleaseOnDrop(release_tx);
        let sync = s.spawn(|| run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id)));
        let in_window = entered_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("phase A never reached its branch section");
        assert_eq!(in_window, fx.main_repo);
        // The disable lands inside the window: deletion commit D on
        // `dev`, sharing off, generation bumped, push still blocked.
        let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
        assert!(!res.pushed, "{:?}", res);
        deletion = g(&fx.main_dir, &["rev-parse", "dev"]);
        assert!(ss::read_shared_import(&fx.main_db, fx.main_repo)
            .disabling
            .is_some());
        // A participant's commit C — a child of the pre-disable tip,
        // still carrying `.sdh/` — lands on origin/dev, and the local
        // remote-tracking ref sees it.
        fs::remove_file(&hook).unwrap();
        let p = g(&fx.main_dir, &["rev-parse", "origin/dev"]);
        let tree = g(&fx.main_dir, &["rev-parse", &format!("{}^{{tree}}", p)]);
        let c = g(
            &fx.main_dir,
            &["commit-tree", &tree, "-p", &p, "-m", "participant work"],
        );
        g(
            &fx.main_dir,
            &["push", "-q", "origin", &format!("{}:dev", c)],
        );
        g(&fx.main_dir, &["fetch", "-q", "origin"]);
        drop(_release);
        sync.join().unwrap();
    });

    // The stale pass must not have reset `dev` over the disable's
    // deletion: the branch still points at D, the marker still waits
    // for the retry, and no backup ref was created by a reset.
    assert_eq!(
        g(&fx.main_dir, &["rev-parse", "dev"]),
        deletion,
        "the obsolete pass must not roll dev back over the disable's commit"
    );
    assert!(ss::read_shared_import(&fx.main_db, fx.main_repo)
        .disabling
        .is_some());
    let backup = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "refs/sdh-backup/dev"])
        .current_dir(&fx.main_dir)
        .output()
        .unwrap();
    assert!(
        !backup.status.success(),
        "reset_to_origin must not have run for the stale pass"
    );
}

/// T-000243 review (thirteenth pass): the generation gate covers PHASE
/// B too — a pass captured before a repath must not commit or push
/// from the checkout it no longer owns. Before the fix the deferred
/// half still ran (only the status settlement was suppressed), so the
/// old checkout's files, refs and remote all stayed untouched is the
/// assertion that matters.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_repathed_repo_makes_its_phase_a_pass_skip_phase_b() {
    let fx = two_installs();
    fx.enable_main();
    // A spec waits for phase B to carry it to origin.
    write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
    let shared = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
    let dev_before = g(&fx.main_dir, &["rev-parse", "dev"]);
    // The checkout is rebound while the pass waits for phase B.
    rebind_local_path(
        &fx.main_db,
        fx.main_repo,
        Some(fx.helper_dir.to_str().unwrap()),
    )
    .unwrap();
    let _out = shared.finish(&fx.main_db, Some(&gb()));
    assert_eq!(
        g(&fx.main_dir, &["rev-parse", "dev"]),
        dev_before,
        "the stale pass must not commit from the old checkout"
    );
    assert_eq!(
        fx.remote_file("dev", "docs/superpowers/specs/x.md"),
        None,
        "the stale pass must not push from the old checkout"
    );
}

/// T-000243 review (fourteenth pass): `after_fetch` released the policy
/// guard after the branch section and THEN ran `import_incoming` and the
/// canon adoption — a repath landing in that window let an obsolete pass
/// import the old checkout's rows and reconcile them into the NEW
/// binding's `docs/bug-reports.md`. The whole side-effecting tail now
/// sits inside the same guarded, freshness-gated hold.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_repath_during_after_fetch_stops_the_import_from_the_old_checkout() {
    let fx = two_installs();
    fx.make_participant();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    fx.sync_main();
    let imp_before = ss::read_shared_import(&fx.main_db, fx.main_repo);
    let helper_bugs_before =
        fs::read_to_string(fx.helper_dir.join("docs/bug-reports.md")).unwrap_or_default();

    // A bug row the pass's checkout holds in HEAD but the import has not
    // seen yet — exactly what `import_incoming` would pick up.
    write(
        &fx.main_dir,
        "docs/bug-reports.md",
        &bugs_md(&[note(
            "B-500001",
            "committed in the stale checkout",
            "created",
            0,
        )]),
    );
    g(&fx.main_dir, &["add", "docs/bug-reports.md"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "bug row"]);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<i64>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<i64>();
    install_after_fetch_probe(fx.main_repo, &fx.main_dir, entered_tx, release_rx);
    let project = fx
        .main_db
        .list_all_repos()
        .unwrap()
        .into_iter()
        .find_map(|r| r.project_id);
    std::thread::scope(|s| {
        let _release = ReleaseOnDrop(release_tx);
        let sync = s.spawn(|| run_phase_a(&fx.main_db, Some(&gb()), project));
        let in_window = entered_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("phase A never reached after_fetch");
        assert_eq!(in_window, fx.main_repo);
        // The checkout is rebound while the pass waits before its
        // guarded section: the generation moves under both spellings.
        rebind_local_path(
            &fx.main_db,
            fx.main_repo,
            Some(fx.helper_dir.to_str().unwrap()),
        )
        .unwrap();
        drop(_release);
        sync.join().unwrap();
    });

    // The stale pass imported NOTHING: no row in the database, no blob
    // bookkeeping, and the new binding's bug file was not regenerated
    // with the old checkout's rows.
    assert!(
        fx.main_db
            .get_bug_by_display_id(fx.main_repo, "B-500001")
            .unwrap()
            .is_none(),
        "the obsolete pass must not import the old checkout's bug row"
    );
    let imp_after = ss::read_shared_import(&fx.main_db, fx.main_repo);
    assert_eq!(
        imp_after.blobs.get("docs/bug-reports.md"),
        imp_before.blobs.get("docs/bug-reports.md"),
        "the import bookkeeping must not move for a stale pass"
    );
    assert_eq!(
        fs::read_to_string(fx.helper_dir.join("docs/bug-reports.md")).unwrap_or_default(),
        helper_bugs_before,
        "reconcile must not write the old checkout's rows into the new binding"
    );
}

/// T-000243 review (sixth pass): `accept_new_main_branch` resolves the
/// status between phase A and `finish` — the generation bump makes the
/// older refused pass stale, so it cannot restore the rejection the
/// user just accepted.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_accepted_main_branch_is_not_restored_by_a_stale_pass() {
    let fx = two_installs();
    fx.make_participant();
    // The owner moves the dev branch: the helper's pin now refuses it.
    let structure = fs::read_to_string(fx.main_dir.join(".sdh/project.json")).unwrap();
    let moved = structure.replace("\"dev_branch\": \"dev\"", "\"dev_branch\": \"next\"");
    assert_ne!(moved, structure, "the fixture structure must carry the pin");
    write(&fx.main_dir, ".sdh/project.json", &moved);
    g(&fx.main_dir, &["add", ".sdh"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "move dev branch"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    // The first sync settles the untrusted status; a second phase A
    // captures the same refusal in a fresh pass.
    fx.sync_helper();
    assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));
    let project = fx
        .helper_db
        .list_all_repos()
        .unwrap()
        .into_iter()
        .find_map(|r| r.project_id);
    let shared = run_phase_a(&fx.helper_db, Some(&gb()), project);
    // The user accepts the new branch: pin and status are cleared.
    accept_new_main_branch(&fx.helper_db, fx.helper_repo).unwrap();
    assert_eq!(fx.helper_status(), None);
    // The stale pass must not settle the refusal back.
    let _out = shared.finish(&fx.helper_db, Some(&gb()));
    assert_eq!(
        fx.helper_status(),
        None,
        "the accepted branch must not be refused again by a stale pass"
    );
}

/// T-000243 review (seventh pass): an obsolete disable retry must not
/// clear a NEWER pending-disable marker. `clear_disabling` verifies the
/// lifecycle generation it was started under — a re-enable plus a fresh
/// disable bumped it meanwhile, so the old retry's cleanup is refused.
#[test]
fn an_obsolete_retry_cannot_clear_a_newer_disable_marker() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    let mut imp = ss::SharedImport::default();
    imp.disabling = Some("dev".into());
    ss::write_shared_import(&db, repo.id, &imp).unwrap();
    // The retry pass starts under the current generation…
    let gen0 = lifecycle_generation(repo.id, root);
    // …then a newer lifecycle lands: re-enable + a fresh disable.
    bump_lifecycle_generation(repo.id, root);
    bump_lifecycle_generation(repo.id, root);
    assert_eq!(
        clear_disabling(&db, repo.id, root, gen0).unwrap(),
        false,
        "the obsolete retry must leave the newer marker alone"
    );
    assert_eq!(
        ss::read_shared_import(&db, repo.id).disabling.as_deref(),
        Some("dev")
    );
    // The retry of the CURRENT operation may clear it.
    let now = lifecycle_generation(repo.id, root);
    assert_eq!(clear_disabling(&db, repo.id, root, now).unwrap(), true);
    assert!(ss::read_shared_import(&db, repo.id).disabling.is_none());
}

/// T-000243 review (seventh pass): the generation key carries the local
/// path — rebinding the repo must stale passes keyed by the old
/// spelling, on both sides of the change. Eighth pass: the rebind is
/// one guarded operation, so the invalidation cannot be split from
/// the binding write.
#[test]
fn a_repathed_repo_invalidates_passes_keyed_by_the_old_path() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    db.set_repo_local_path(repo.id, Some("/old/root")).unwrap();
    let old = Path::new("/old/root");
    let new = Path::new("/new/root");
    let g_old = lifecycle_generation(repo.id, old);
    let g_new = lifecycle_generation(repo.id, new);
    rebind_local_path(&db, repo.id, Some("/new/root")).unwrap();
    assert_ne!(
        lifecycle_generation(repo.id, old),
        g_old,
        "a pass captured under the old path must go stale"
    );
    assert_ne!(lifecycle_generation(repo.id, new), g_new);
    // Ninth pass: a spelling that differs only by a trailing separator
    // compares EQUAL under `Path` but is a DIFFERENT literal generation
    // key — both spellings must be bumped, never normalized away.
    let g_trailing = lifecycle_generation(repo.id, Path::new("/new/root/"));
    rebind_local_path(&db, repo.id, Some("/new/root/")).unwrap();
    assert_ne!(
        lifecycle_generation(repo.id, Path::new("/new/root/")),
        g_trailing,
        "the new spelling's own key must be bumped too"
    );
}

/// T-000243 review (eighth pass): an OBSOLETE phase-A cleanup — one
/// whose `NotFound` observation predates a newer accepted structure —
/// must not erase the role the newer lifecycle established. The
/// freshness gate compares the cleanup's expected generation with the
/// current one under the guard.
#[test]
fn an_obsolete_cleanup_cannot_erase_a_newer_role() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    db.set_shared_role(repo.id, Some("contributor")).unwrap();
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    // Sync A observed `NotFound` under generation g0 and paused…
    let g0 = lifecycle_generation(repo.id, root);
    // …then the owner republished and sync B accepted: a NEW lifecycle.
    db.set_shared_role(repo.id, Some("pending")).unwrap();
    bump_lifecycle_generation(repo.id, root);
    // A resumes: its cleanup is obsolete — the gate refuses the write.
    assert_eq!(foreign_state_cleanup(&db, repo.id, root, g0), 0);
    assert_eq!(
        db.get_shared_state(repo.id).unwrap().shared_role.as_deref(),
        Some("pending"),
        "the newer accepted role must survive the obsolete cleanup"
    );
    // The same cleanup under the CURRENT generation does clear — and
    // reports its bump count so a same-pass pin cleanup stays gated
    // on the RESULT (ninth pass).
    let now = lifecycle_generation(repo.id, root);
    assert_eq!(foreign_state_cleanup(&db, repo.id, root, now), 1);
    assert_eq!(db.get_shared_state(repo.id).unwrap().shared_role, None);
    assert_eq!(
        lifecycle_generation(repo.id, root),
        now + 1,
        "the reported bump count matches the generation move"
    );
}

/// T-000243 review (eighth pass): the pass's own transition is gated
/// the same way — a stale `expected` skips the write entirely.
#[test]
fn a_stale_expected_generation_skips_the_passs_own_transition() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    let g0 = lifecycle_generation(repo.id, root);
    let mut pass = new_pass(&repo, root, "me");
    // A foreign lifecycle lands before the pass's own write.
    bump_lifecycle_generation(repo.id, root);
    pass_role_transition(&mut pass, &db, Some("contributor"), g0);
    assert_eq!(
        db.get_shared_state(repo.id).unwrap().shared_role,
        None,
        "the obsolete transition must not write"
    );
    assert_eq!(pass.own_bumps, 0, "and must not count a bump it skipped");
}

/// T-000243 review (seventh pass): a newer phase-A `NotFound` cleanup
/// (belongs to no pass) clears the cached role — an OLDER pass refused
/// as untrusted must not settle `shared_untrusted` back over it.
#[test]
fn a_newer_not_found_cleanup_stales_an_older_refused_pass() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    db.set_shared_role(repo.id, Some("contributor")).unwrap();
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    let mut pass = new_pass(&repo, root, "me");
    pass.note_untrusted("structure refused".into());
    let g0 = lifecycle_generation(repo.id, root);
    pass.seal_lifecycle_gen(g0);
    // The newer sync's phase A finds no structure at all: the cleanup
    // is a lifecycle transition even though it produces no pass. Its
    // own generation is still current, so the gate lets it through.
    foreign_state_cleanup(&db, repo.id, root, g0);
    let mut sync = SharedSync::empty();
    sync.passes.push(pass);
    let _out = sync.finish(&db, None);
    assert_eq!(
        db.get_shared_state(repo.id).unwrap().shared_status,
        None,
        "the stale refusal must not be restored over the cleanup"
    );
}

/// T-000243 review (seventh pass): the counterpart — a pass's OWN
/// lifecycle transition (role adoption) bumps the generation too, but
/// `seal_lifecycle_gen` forgives exactly its own bumps, so the pass
/// still settles its status.
#[test]
fn a_passs_own_role_adoption_does_not_stale_it() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    let g0 = lifecycle_generation(repo.id, root);
    let mut pass = new_pass(&repo, root, "me");
    pass_role_transition(&mut pass, &db, Some("contributor"), g0);
    pass.note(SharedStatus::NoOwnBranch, "");
    pass.seal_lifecycle_gen(g0);
    let mut sync = SharedSync::empty();
    sync.passes.push(pass);
    let _out = sync.finish(&db, None);
    assert_eq!(
        db.get_shared_state(repo.id)
            .unwrap()
            .shared_status
            .as_deref(),
        Some("no_own_branch"),
        "the pass's own transition must not stale it"
    );
}

/// T-000243 review (eighteenth pass): the auto-commit branch IS the
/// pass's own branch — changing or clearing it mid-pass must bump the
/// lifecycle generation, or phase B keeps committing and pushing to
/// the branch set the pass captured.
#[test]
fn changing_the_autocommit_branch_bumps_the_lifecycle_generation() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    let dir = tempfile::TempDir::new().unwrap();
    db.set_repo_local_path(repo.id, Some(dir.path().to_str().unwrap()))
        .unwrap();
    let stored = db.get_repository(repo.id).unwrap().local_path.unwrap();
    let root = Path::new(&stored);
    let g0 = lifecycle_generation(repo.id, root);
    set_autocommit_branch_guarded(&db, repo.id, Some("dev")).unwrap();
    assert!(
        lifecycle_generation(repo.id, root) > g0,
        "setting the branch must stale in-flight passes"
    );
    let g1 = lifecycle_generation(repo.id, root);
    set_autocommit_branch_guarded(&db, repo.id, Some("dev")).unwrap();
    assert_eq!(
        lifecycle_generation(repo.id, root),
        g1,
        "a no-op set must not stale passes"
    );
    set_autocommit_branch_guarded(&db, repo.id, None).unwrap();
    assert!(
        lifecycle_generation(repo.id, root) > g1,
        "clearing the branch must stale in-flight passes"
    );
}

/// T-000243 review (second pass): every writer of the policy-bearing
/// structure waits for the per-repo guard — `enable_shared_mode`,
/// `approve_join_request` and `disable_shared_mode` (it commits the
/// deletion of `.sdh/`) are not answered while a policy section holds it.
/// The end-to-end interleaving with phase B and the OFF setter is
/// `an_approval_and_a_specs_toggle_never_publish_a_stale_on_structure`.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn structure_writers_wait_for_the_policy_guard() {
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    db.set_setting("github_login", "Owner").unwrap();
    db.upsert_repository("Owner/api", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository_by_name("Owner/api").unwrap();
    // A bare folder with a `.git` entry passes `repo_root`; every writer
    // then reaches the guard without spawning git (they fail fast on the
    // missing project / dev branch / checkout only after the release).
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    db.set_repo_local_path(repo.id, Some(dir.path().to_str().unwrap()))
        .unwrap();
    db.set_shared_mode(repo.id, true).unwrap();
    db.set_shared_role(repo.id, Some("main")).unwrap();

    let guard = specs_policy_guard(repo.id);
    let (en_tx, en_rx) = std::sync::mpsc::channel();
    let (ap_tx, ap_rx) = std::sync::mpsc::channel();
    let (di_tx, di_rx) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        let held = guard.lock().unwrap();
        s.spawn(|| {
            let _ = en_tx.send(enable_shared_mode(&db, &gb(), repo.id, false));
        });
        s.spawn(|| {
            let _ = ap_tx.send(approve_join_request(&db, Some(&gb()), repo.id, "someone"));
        });
        s.spawn(|| {
            let _ = di_tx.send(disable_shared_mode(&db, &gb(), repo.id));
        });
        assert!(
            en_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "enable must wait for the policy guard"
        );
        assert!(
            ap_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the approval must wait for the policy guard"
        );
        assert!(
            di_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "disable must wait for the policy guard"
        );
        // Release before the scope joins the writers.
        drop(held);
    });
}

/// T-000243 review (already-shared repos): a user rule that keeps the
/// folder ignored while the effective policy is ON must not silently kill
/// the transport — the recurring pass diagnoses it (once per change) and
/// never removes the rule by itself.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_user_rule_ignoring_specs_is_diagnosed_while_the_policy_is_on() {
    let fx = two_installs();
    fx.make_participant();
    // This repo's own case: a user rule that hides the folder without
    // naming it, kept by the owner on purpose (never auto-removed).
    write(&fx.main_dir, ".gitignore", "superpowers/\n");
    write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");

    // Enabled with OFF: the folder is not a shared path, its rules are the
    // user's own business — no diagnostic, no note, nothing travels.
    assert!(set_repo_share_specs(&fx.main_db, fx.main_repo, false)
        .unwrap()
        .is_none());
    let out = fx.sync_main();
    assert!(
        !out.issues
            .iter()
            .any(|i| i.target.as_deref() == Some(".gitignore")),
        "{:?}",
        out.issues
    );
    assert_eq!(fx.remote_file("dev", "docs/superpowers/specs/x.md"), None);

    // Flipped ON later, after the repo is already shared: the setter says
    // right away that user rules still hide the folder ...
    let note = set_repo_share_specs(&fx.main_db, fx.main_repo, true)
        .unwrap()
        .expect("the ON transition of an already-shared repo must warn");
    assert!(note.contains("superpowers/"), "{}", note);
    // ... and the recurring pass diagnoses it instead of silently sending
    // nothing.
    let out = fx.sync_main();
    let diag = out
        .issues
        .iter()
        .find(|i| i.code == Code::ManagedFileFailed && i.target.as_deref() == Some(".gitignore"))
        .expect("the silently blocked specs must be diagnosed");
    assert!(
        diag.detail
            .as_deref()
            .unwrap_or_default()
            .contains("superpowers/"),
        "{:?}",
        diag
    );
    // The rule survived: removal stays behind the preflight confirmation.
    assert_eq!(
        fs::read_to_string(fx.main_dir.join(".gitignore")).unwrap(),
        "superpowers/\n"
    );
    // And nothing was silently committed: the folder is ignored, so no
    // specs pathspec had anything to send.
    assert_eq!(fx.remote_file("dev", "docs/superpowers/specs/x.md"), None);
    assert_eq!(
        g(&fx.main_dir, &["ls-files", "--", "docs/superpowers/"]),
        ""
    );

    // Opting out stops the diagnosis: the folder is the user's own
    // business again, no issue, no noise.
    set_repo_share_specs(&fx.main_db, fx.main_repo, false).unwrap();
    let out = fx.sync_main();
    assert!(
        !out.issues
            .iter()
            .any(|i| i.target.as_deref() == Some(".gitignore")),
        "{:?}",
        out.issues
    );
}

fn sample_structure() -> ProjectStructure {
    ProjectStructure {
        format: 1,
        project: ss::StructProject {
            name: "Acme".into(),
            project_type: "standard".into(),
        },
        main: ss::StructMain {
            login: "Owner".into(),
            dev_branch: "dev".into(),
        },
        repos: vec![ss::StructRepo {
            github: "Owner/api".into(),
            role: "server".into(),
            share_specs: None,
        }],
        microservices: vec![],
        topology: None,
        former: Vec::new(),
        public_ok: false,
        peers: Vec::new(),
        participants: vec![],
    }
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn chronology_v2_repairs_seed_and_rejects_a_late_legacy_writer() {
    use crate::sync::edit_clocks::{
        ledger_path, render_protocol, value_hash, ClockEntry, ClockLedger, FILE_KEY,
    };

    let fx = two_installs();
    let git = gb();
    let root = &fx.main_dir;
    let path = "docs/todo-notes.md";
    let clock = ledger_path(path);
    let old = b"obsolete note\n";
    let edit_date = "--date=2025-01-01T00:00:00Z";
    let activation_date = "2025-01-02T00:00:00Z";
    let edit_time = 1_735_689_600;
    let seed_time = edit_time + 86_400;
    let mut structure = sample_structure();
    structure.participants.push(ss::Participant {
        login: "helper".into(),
        branch: "helper-dev".into(),
        band_start: 500_000,
    });
    write(
        root,
        STRUCTURE_REL_PATH,
        &serde_json::to_string(&structure).unwrap(),
    );
    write(
        root,
        &app_version_rel_path("owner"),
        r#"{"app_version":"1.25.2"}"#,
    );
    write(
        root,
        &app_version_rel_path("helper"),
        r#"{"app_version":"1.25.2"}"#,
    );
    write(root, path, std::str::from_utf8(old).unwrap());
    g(
        root,
        &["add", "-f", STRUCTURE_REL_PATH, ".sdh/app-versions", path],
    );
    g(
        root,
        &[
            "commit",
            "-qm",
            "accept shared data",
            "--date=2024-12-31T00:00:00Z",
        ],
    );
    g(root, &["rm", "-q", path]);
    g(root, &["commit", "-qm", "remove obsolete note", edit_date]);
    let commit = |parent: &str, subject: &str, login: &str, changes: &[(&str, Option<&[u8]>)]| {
        let changes: Vec<_> = changes
            .iter()
            .map(|(path, bytes)| FileChange {
                rel_path: (*path).into(),
                content: bytes.map(|b| {
                    edit_history::committed_bytes(&git, root, b.to_vec(), "100644").unwrap()
                }),
            })
            .collect();
        git_sync::commit_files_onto_rev(
            &git,
            root,
            parent,
            &changes,
            &format!("{subject}\n\nSDH-Participant: {login}"),
            SDH_COMMIT_NAME,
            SDH_COMMIT_EMAIL,
        )
        .unwrap()
        .unwrap()
    };
    let service = "chore(sdh-sync): sync shared files";
    let push = |tip: &str, branch: &str| {
        g(
            root,
            &[
                "push",
                "-q",
                "origin",
                &format!("{tip}:refs/heads/{branch}"),
            ],
        );
    };
    let baseline = commit(
        &g(root, &["rev-parse", "HEAD"]),
        service,
        "owner",
        &[(path, Some(old))],
    );
    let mut ledger = ClockLedger::new(path);
    ledger.stamp(
        FILE_KEY,
        ClockEntry {
            h: value_hash(old),
            t: seed_time,
            src: stamp_src_marker(&baseline, "activation"),
            del: false,
        },
    );
    let activation = commit(
        &baseline,
        ACTIVATION_SUBJECT,
        "owner",
        &[
            (&clock, Some(ledger.serialize().unwrap().as_bytes())),
            (
                PROTOCOL_PATH,
                Some(render_protocol(activation_date, &baseline).as_bytes()),
            ),
        ],
    );
    let helper_version = app_version_rel_path("helper");
    let helper_old = commit(
        &activation,
        service,
        "helper",
        &[(&helper_version, Some(br#"{"app_version":"1.25.0"}"#))],
    );
    push(&activation, "dev");
    push(&helper_old, "helper-dev");
    let fetch = || git_sync::fetch_shared_heads(&git, root).unwrap();
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    let mut pass = new_pass(&repo, root, "owner");
    pass.role = Some(Role::Main);
    pass.structure = Some(structure);
    pass.own_branch = Some("dev".into());
    pass.recipients = vec!["dev".into(), "helper-dev".into()];
    pass.fetched = true;
    let repair = |pass: &mut RepoPass| repair_published_history(&fx.main_db, &git, pass);
    fetch();
    let hold = repair(&mut pass).unwrap_err();
    assert!(
        hold.contains(path) && hold.contains("helper-dev") && hold.contains("1.25.0"),
        "{hold}"
    );
    assert_eq!(fx.remote_rev("dev").unwrap(), activation);
    assert_eq!(fx.remote_rev("helper-dev").unwrap(), helper_old);

    let mut helper_pass = new_pass(&repo, root, "helper");
    helper_pass.role = Some(Role::Contributor);
    helper_pass.structure = pass.structure.clone();
    helper_pass.recipients = vec!["helper-dev".into(), "dev".into()];
    helper_pass.fetched = true;
    publish_held_writer_version(
        &fx.helper_db,
        &git,
        &mut helper_pass,
        r#"{"app_version":"1.25.2"}"#,
    )
    .unwrap();
    let updated = fx.remote_rev("helper-dev").unwrap();
    assert_ne!(updated, helper_old);
    assert_eq!(
        g(root, &["diff", "--name-only", &helper_old, &updated]),
        helper_version
    );
    assert_eq!(fx.remote_rev("dev").unwrap(), activation);
    fetch();
    assert!(repair(&mut pass).unwrap());
    let dev_repaired = fx.remote_rev("dev").unwrap();
    let helper_repaired = fx.remote_rev("helper-dev").unwrap();
    let check_deleted = |branch| {
        assert!(fx.remote_file(branch, path).is_none());
        let marker = fx.remote_file(branch, PROTOCOL_PATH).unwrap();
        let protocol = crate::sync::edit_clocks::parse_protocol(marker.as_bytes()).unwrap();
        assert_eq!(protocol.chronology, RECOVERED_CHRONOLOGY_VERSION);
        assert_eq!(protocol.activated_at, activation_date);
        assert_eq!(protocol.baseline_commit, baseline);
        let ledger =
            ClockLedger::parse_at(fx.remote_file(branch, &clock).unwrap().as_bytes(), &clock)
                .unwrap();
        let tombstone = ledger.get(FILE_KEY).unwrap();
        assert!(tombstone.del);
        assert_eq!(tombstone.t, edit_time);
    };
    check_deleted("dev");
    check_deleted("helper-dev");
    fetch();
    assert!(!repair(&mut pass).unwrap());
    assert_eq!(fx.remote_rev("dev").unwrap(), dev_repaired);

    ledger.stamp(
        FILE_KEY,
        ClockEntry {
            h: value_hash(old),
            t: seed_time + 1,
            src: stamp_src_marker(&helper_repaired, path),
            del: false,
        },
    );
    let late = commit(
        &helper_repaired,
        service,
        "helper",
        &[
            (path, Some(old)),
            (&clock, Some(ledger.serialize().unwrap().as_bytes())),
        ],
    );
    push(&late, "helper-dev");
    fetch();
    assert!(repair(&mut pass).unwrap());
    check_deleted("dev");
    check_deleted("helper-dev");
    fetch();
    assert!(!repair(&mut pass).unwrap());

    let helper = &fx.helper_dir;
    g(helper, &["pull", "-q", "--ff-only", "origin", "helper-dev"]);
    git_sync::fetch_shared_heads(&git, helper).unwrap();
    assert!(!helper.join(path).exists());
    let incoming = g(helper, &["rev-parse", "HEAD"]);
    let tree = g(helper, &["rev-parse", "HEAD^{tree}"]);
    let service_identity = [
        format!("user.name={SDH_COMMIT_NAME}"),
        format!("user.email={SDH_COMMIT_EMAIL}"),
    ];
    let parked = g(
        helper,
        &[
            "-c",
            &service_identity[0],
            "-c",
            &service_identity[1],
            "commit-tree",
            &tree,
            "-p",
            &helper_repaired,
            "-m",
            service,
            "-m",
            "SDH-Participant: helper",
        ],
    );
    let adopt = |tree: &str, local: &str, incoming: &str| {
        let join = g(
            helper,
            &[
                "-c",
                &service_identity[0],
                "-c",
                &service_identity[1],
                "commit-tree",
                tree,
                "-p",
                local,
                "-p",
                incoming,
                "-m",
                TRANSPORT_MERGE_SUBJECT,
                "-m",
                "SDH-Participant: helper",
            ],
        );
        g(helper, &["merge", "-q", "--ff-only", &join]);
        join
    };
    adopt(&tree, &parked, &incoming);
    git_sync::config_set(&git, helper, DRIVER_AUTHORITY_KEY, "owner dev").unwrap();
    let dev = fx.remote_rev("dev").unwrap();
    let marker = recovered_marker(&git, root, &dev).unwrap().unwrap();
    let other = "docs/backend-requirements/REQ-012.md";
    let scope = [
        path.into(),
        other.into(),
        crate::sync::edit_clocks::CLOCKS_DIR.into(),
    ];
    let primary = |file: &str, text: &str| {
        write(helper, file, text);
        let mut diagnostics = Vec::new();
        let held = stamp_worktree_with_layout(
            &git,
            helper,
            &scope,
            true,
            Some(&marker),
            BTreeSet::new(),
            &super::super::local_req_closure::DeletionFences::default(),
            &mut diagnostics,
        )
        .unwrap();
        assert!(
            held.is_empty() && diagnostics.is_empty(),
            "{held:?}: {diagnostics:?}"
        );
        let clock = ledger_path(file);
        let stamp = ClockLedger::parse_at(&fs::read(helper.join(&clock)).unwrap(), &clock)
            .unwrap()
            .get(FILE_KEY)
            .unwrap()
            .clone();
        assert!(stamp.src.starts_with("w2:"));
        g(helper, &["add", "-f", file, &clock]);
        g(
            helper,
            &[
                "-c",
                &service_identity[0],
                "-c",
                &service_identity[1],
                "commit",
                "-qm",
                service,
                "-m",
                "SDH-Participant: helper",
            ],
        );
        stamp
    };
    // Two actual stamping passes, with publication held until both exist.
    let edits = [
        (path, "a genuinely new note"),
        (other, "an independent new requirement"),
    ];
    let stamps = edits.map(|(file, text)| primary(file, &format!("{text}\n")));
    let local = g(helper, &["rev-parse", "HEAD"]);
    let plan = |stage: &str, source: &str, target: &str| {
        let LocalCommits::IncludesParkedJoin(parked) =
            classify_local_commits(&git, helper, source, Some(target), true, false, true).unwrap()
        else {
            panic!("missing checked parked ancestor below {source}");
        };
        assert_eq!(parked.primaries.len(), edits.len());
        shared_commit_on_tip_with_layout(
            &git,
            helper,
            source,
            target,
            "helper",
            &scope,
            &[],
            &None,
            true,
            &mut vec![],
            Some((&parked, pass.structure.as_ref().unwrap())),
            false,
        )
        .unwrap_or_else(|error| panic!("{stage}: {error}"))
    };
    assert_eq!(
        fx.remote_rev("helper-dev").as_deref(),
        Some(incoming.as_str())
    );
    let next_incoming = commit(
        &incoming,
        service,
        "helper",
        &[(&helper_version, Some(br#"{"app_version":"1.25.3"}"#))],
    );
    push(&next_incoming, "helper-dev");
    git_sync::fetch_shared_heads(&git, helper).unwrap();
    g(
        helper,
        &[
            "-c",
            &service_identity[0],
            "-c",
            &service_identity[1],
            "merge",
            "--no-ff",
            "-qm",
            &format!("{TRANSPORT_MERGE_SUBJECT}\n\nSDH-Participant: helper"),
            &next_incoming,
        ],
    );
    let post_merge = g(helper, &["rev-parse", "HEAD"]);
    assert_eq!(g(helper, &["rev-parse", "HEAD^"]), local);
    let detached = plan("first delivery", &post_merge, &next_incoming).unwrap();
    assert_eq!(
        g(helper, &["rev-parse", &format!("{detached}^")]),
        next_incoming
    );
    for ((file, _), original) in edits.into_iter().zip(stamps) {
        let published = committed_ledger(&git, helper, &detached, file, true)
            .unwrap()
            .unwrap();
        let bound = published.get(FILE_KEY).unwrap();
        assert_eq!(
            (bound.t, &bound.h, bound.del),
            (original.t, &original.h, original.del)
        );
        assert_ne!(bound.src, original.src);
    }
    g(
        helper,
        &[
            "push",
            "-q",
            "origin",
            &format!("{detached}:refs/heads/helper-dev"),
        ],
    );
    assert_eq!(g(helper, &["rev-parse", "HEAD"]), post_merge);
    assert!(!Command::new("git")
        .args(["cat-file", "-e", &parked])
        .current_dir(&fx.origin)
        .status()
        .unwrap()
        .success());
    git_sync::fetch_shared_heads(&git, helper).unwrap();
    assert_eq!(plan("retry before adoption", &post_merge, &detached), None);
    // A fully tree-identical join can retain both changed documents and
    // journals once the incoming tree independently proves both edits.
    // It must not drop the original introduction records, or publish
    // their ancestry on a later pass.
    let tree = g(helper, &["rev-parse", &format!("{detached}^{{tree}}")]);
    let adopted = adopt(&tree, &post_merge, &detached);
    assert_eq!(
        plan("retry after tree-identical adoption", &adopted, &detached),
        None
    );
    fetch();
    assert!(repair(&mut pass).unwrap());
    for (file, text) in edits {
        assert_eq!(fx.remote_file("dev", file).unwrap().trim(), text);
        assert_eq!(fx.remote_file("helper-dev", file).unwrap().trim(), text);
    }
    fetch();
    assert!(!repair(&mut pass).unwrap());
}

#[test]
fn status_note_ui_detail_is_coded_where_the_ui_needs_a_code() {
    let note = |detail: &str, ui: Option<&str>| StatusNote {
        status: SharedStatus::Untrusted,
        detail: detail.to_string(),
        diverged: None,
        rejected_branch: None,
        ui: ui.map(String::from),
    };
    // A changed dev branch: the UI gets the code, the issue keeps the text.
    let coded = ss::dev_branch_changed_reason("dev", "next");
    let n = note(&ss::humanize_untrusted_reason(&coded), Some(&coded));
    assert_eq!(n.ui_detail().as_deref(), Some(coded.as_str()));
    assert_eq!(n.detail, "dev branch changed from dev to next");
    // Any other reason is shown as text.
    assert_eq!(
        note("main is not the repo owner", None)
            .ui_detail()
            .as_deref(),
        Some("main is not the repo owner")
    );
    assert_eq!(note("  ", None).ui_detail(), None);
}

#[test]
fn shared_state_decides_sharedness() {
    let st = |mode, role: Option<&str>| RepoSharedState {
        repo_id: 1,
        shared_mode: mode,
        shared_role: role.map(String::from),
        shared_status: None,
        shared_status_detail: None,
        share_specs: true,
        rule_proposals_mode: "auto".to_string(),
        public_hold: false,
    };
    assert!(!is_shared_state(&st(false, None)));
    assert!(is_shared_state(&st(true, None)));
    assert!(is_shared_state(&st(false, Some("contributor"))));
    assert!(is_shared_state(&st(false, Some("pending"))));
}

// ----- pathspec per role ------------------------------------------------

#[test]
fn pathspec_per_role() {
    let main = shared_pathspec(Role::Main, "Owner", true);
    assert!(main.iter().any(|p| p == PROTOCOL_PATH));
    assert!(sole_writer(PROTOCOL_PATH));
    for p in [
        "docs/todo.md",
        "docs/done.md",
        "docs/bug-reports.md",
        "docs/InOutBox",
        "docs/server-api",
        "docs/backend-requirements",
        ".gitignore",
        ".gitattributes",
        ".sdh/project.json",
        ".sdh/requests",
        "docs/sdh_skills",
        "docs/superpowers",
        "docs/codex",
    ] {
        assert!(main.iter().any(|x| x == p), "main lacks {}", p);
    }
    assert_eq!(exclude_specs(&main).len(), 2);

    // T-000243: the specs folder leaves the pathspec of BOTH roles when the
    // policy is off; `docs/sdh_skills/` stays main-only either way.
    // T-000247: `docs/codex/` is main-only under the same flag.
    let main_off = shared_pathspec(Role::Main, "Owner", false);
    assert!(!main_off.iter().any(|x| x == "docs/superpowers"));
    assert!(!main_off.iter().any(|x| x == "docs/codex"));
    assert!(main_off.iter().any(|x| x == "docs/sdh_skills"));

    let contributor = shared_pathspec(Role::Contributor, "helper", true);
    assert!(contributor.iter().any(|x| x == "docs/todo.md"));
    assert!(contributor.iter().any(|x| x == "docs/superpowers"));
    // T-000190: the only `.sdh` paths of a non-main role are its own
    // version file and the edit-clock ledgers (T-000265 — every
    // publishing role carries them, they merge by CRDT union) — never
    // the owner-only structure or requests dir.
    assert!(contributor.iter().all(|x| !x.starts_with(".sdh")
        || x == ".sdh/app-versions/helper.json"
        || x == crate::sync::edit_clocks::CLOCKS_DIR));
    assert!(!contributor.iter().any(|x| x == "docs/sdh_skills"));
    // T-000247: a helper never publishes the codex mirror — it arrives
    // through merge/ff, not through the helper's commits.
    assert!(!contributor.iter().any(|x| x == "docs/codex"));
    assert!(exclude_specs(&contributor).is_empty());

    let contributor_off = shared_pathspec(Role::Contributor, "helper", false);
    assert!(!contributor_off.iter().any(|x| x == "docs/superpowers"));
    assert!(!contributor_off.iter().any(|x| x == "docs/codex"));

    // A pending helper sends only its request and its own version file —
    // specs never travel for it, whatever the flag says.
    for flag in [true, false] {
        assert_eq!(
            shared_pathspec(Role::Pending, "helper", flag),
            vec![
                ".sdh/requests/helper.json".to_string(),
                ".sdh/app-versions/helper.json".to_string(),
            ]
        );
    }

    // An empty or unsafe login must not produce `.sdh/app-versions/.json`:
    // the path is skipped, never guessed (preflight callers pass "").
    assert!(shared_pathspec(Role::Main, "", true)
        .iter()
        .all(|x| !x.starts_with(APP_VERSIONS_REL_DIR)));
    assert_eq!(
        shared_pathspec(Role::Pending, "", true),
        vec![".sdh/requests/.json".to_string()]
    );
}

// ----- app versions (T-000190) ------------------------------------------

#[test]
fn own_app_version_writes_once() {
    let tmp = tempfile::TempDir::new().unwrap();
    write_own_app_version(tmp.path(), "Helper").unwrap();
    let path = tmp.path().join(".sdh/app-versions/helper.json");
    let body = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        body,
        format!("{{\"app_version\":\"{}\"}}\n", env!("CARGO_PKG_VERSION"))
    );
    // Same bytes — no rewrite (the mtime must not move).
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    write_own_app_version(tmp.path(), "Helper").unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
}

#[test]
fn app_version_parse_is_never_guessed() {
    assert_eq!(parse_app_version("{}"), None);
    assert_eq!(parse_app_version("not json"), None);
    assert_eq!(parse_app_version("{\"app_version\":1}"), None);
    assert_eq!(
        parse_app_version("{\"app_version\":\"1.23.0\"}").as_deref(),
        Some("1.23.0")
    );
}

/// T-000190: both installs publish `.sdh/app-versions/<login>.json` on the
/// dev branch, and the owner's activity listing reports them.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn app_versions_reach_dev_and_the_activity() {
    let fx = two_installs();
    fx.make_participant_via_syncs();
    // The owner's next pass merges the helper branch into dev — the
    // contributor's version file lands there with the rest of its share.
    fx.sync_main();
    for login in ["owner", "helper"] {
        let full = format!("{}/{}.json", APP_VERSIONS_REL_DIR, login);
        let body = fx
            .remote_file("dev", &full)
            .unwrap_or_else(|| panic!("{} missing on dev", full));
        assert_eq!(
            body,
            format!("{{\"app_version\":\"{}\"}}\n", env!("CARGO_PKG_VERSION")),
            "{} on dev",
            full
        );
    }
    // A steady-state sync writes nothing new.
    fx.sync_main();
    let rows = participants_activity(&fx.main_db, &gb(), fx.main_repo).unwrap();
    let by_login: HashMap<String, Option<String>> = rows
        .iter()
        .map(|r| (r.login.to_ascii_lowercase(), r.app_version.clone()))
        .collect();
    let want = Some(env!("CARGO_PKG_VERSION").to_string());
    assert_eq!(by_login.get("owner"), Some(&want));
    assert_eq!(by_login.get("helper"), Some(&want));

    let tip = git_sync::commit_files_onto_rev(
        &gb(),
        &fx.main_dir,
        &g(&fx.main_dir, &["rev-parse", "origin/helper-dev"]),
        &[FileChange {
            rel_path: app_version_rel_path("helper").into(),
            content: Some(FileContent::Bytes(
                b"{\"app_version\":\"9.1.0\"}\n".to_vec(),
            )),
        }],
        "publish participant update",
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
    .unwrap()
    .unwrap();
    g(
        &fx.main_dir,
        &["update-ref", "refs/remotes/origin/helper-dev", &tip],
    );
    let rows = participants_activity(&fx.main_db, &gb(), fx.main_repo).unwrap();
    let helper = rows.iter().find(|row| row.login == "helper").unwrap();
    assert_eq!(helper.app_version.as_deref(), Some("9.1.0"));
    assert_eq!(
        app_versions_at(&gb(), &fx.main_dir, "origin/dev").get("helper"),
        want.as_ref()
    );
}

// ----- owner side ---------------------------------------------------------

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn main_commits_the_current_branch_and_pushes() {
    let fx = two_installs();
    fx.enable_main();
    assert!(fx
        .remote_file("dev", ".sdh/project.json")
        .unwrap()
        .contains("\"Owner\""));

    write(&fx.main_dir, "docs/todo.md", &todo(&["T-000001"]));
    let out = fx.sync_main();
    assert_eq!(out.committed, vec!["api".to_string()]);
    assert!(fx
        .remote_file("dev", "docs/todo.md")
        .unwrap()
        .contains("T-000001"));
    // The commit carries the SDH author and the participant trailer.
    let body = g(&fx.main_dir, &["log", "-1", "--format=%an|%B"]);
    assert!(
        body.starts_with("Solo Dev Hub|chore(sdh-sync): sync shared files"),
        "{}",
        body
    );
    assert!(body.contains("SDH-Participant: Owner"), "{}", body);
    // Nothing left to do: a second sync commits nothing and reports nothing.
    let again = fx.sync_main();
    assert!(again.committed.is_empty());
    assert!(again.issues.is_empty(), "{:?}", again.issues);
    // master was never touched.
    assert_eq!(
        fx.remote_rev("master").unwrap(),
        g(&fx.main_dir, &["rev-parse", "master"])
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn main_plumbs_a_merged_todo_into_a_participant_branch() {
    let fx = two_installs();
    // This fixture calls shared phases directly, bypassing the project
    // sync that normally renders these attributes before committing.
    write(
        &fx.main_dir,
        ".gitattributes",
        &format!("{}\n", SHARED_ATTRIBUTE_LINES.join("\n")),
    );
    g(&fx.main_dir, &["add", ".gitattributes"]);
    g(&fx.main_dir, &["commit", "-qm", "shared merge attributes"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    fx.make_participant();
    assert!(
        g(&fx.main_dir, &["check-attr", "merge", "--", CLOCK_REL]).ends_with(": merge: sdhclocks")
    );
    // The helper adds a task on its own branch.
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    fx.sync_helper();
    assert!(fx
        .remote_file("helper-dev", "docs/todo.md")
        .unwrap()
        .contains("T-500000"));
    assert!(fx
        .remote_file("dev", "docs/todo.md")
        .unwrap()
        .contains("T-500000"));
    fx.sync_main(); // main's dev fast-forwards to the helper's task
    crate::sync::shared_e2e_tests::arm_driver(&fx.main_dir);
    assert!(fs::read_to_string(fx.main_dir.join("docs/todo.md"))
        .unwrap()
        .contains("T-500000"));
    // Main also wrote the structure file into the participant's branch; the
    // helper's next sync fast-forwards onto it (its files are not modified).
    fx.sync_helper();
    assert!(fx.helper_dir.join(".sdh/project.json").exists());
    assert_eq!(fx.helper_status(), None);

    // The helper adds one more and pushes; main adds its own, unsynced.
    write(
        &fx.helper_dir,
        "docs/todo.md",
        &todo(&["T-500000", "T-500001"]),
    );
    fx.sync_helper();
    write(
        &fx.main_dir,
        "docs/todo.md",
        &todo(&["T-000001", "T-500000"]),
    );
    let out = fx.sync_main();
    assert!(out.committed.contains(&"api".to_string()));

    let helper_todo = fx.remote_file("helper-dev", "docs/todo.md").unwrap();
    for id in ["T-000001", "T-500000", "T-500001"] {
        assert!(
            helper_todo.contains(id),
            "participant branch lacks {}:\n{}",
            id,
            helper_todo
        );
    }
    // The dirty owner checkout deferred the merge, but the shared
    // payload already reached origin/dev on top of the helper's push.
    assert_eq!(fx.main_status(), None);
    assert!(
        out.issues.is_empty(),
        "a successful detached publish must not warn: {:?}",
        out.issues
    );
    let dev_todo = fx.remote_file("dev", "docs/todo.md").unwrap();
    for id in ["T-000001", "T-500000", "T-500001"] {
        assert!(dev_todo.contains(id), "origin/dev lacks {id}:\n{dev_todo}");
    }
    // Neither checkout was touched by the plumbing.
    assert_eq!(
        g(&fx.helper_dir, &["branch", "--show-current"]),
        "helper-dev"
    );
    assert_eq!(g(&fx.main_dir, &["branch", "--show-current"]), "dev");

    // T-000248: the NEXT sync finds clean shared paths (the todo was
    // committed by the pass above) and merges the divergence itself —
    // no Merge button click.
    let out = fx.sync_main();
    assert_eq!(fx.main_status(), None, "{:?}", out.issues);
    assert_eq!(fx.main_status_detail(), None);
    assert!(out.committed.contains(&"api".to_string()));
    let parents = g(&fx.main_dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "expected a merge commit on dev: {}",
        parents
    );
    for id in ["T-000001", "T-500000", "T-500001"] {
        assert!(
            fx.remote_file("dev", "docs/todo.md").unwrap().contains(id),
            "origin/dev lacks {} after the auto-merge",
            id
        );
    }
    assert_eq!(g(&fx.main_dir, &["branch", "--show-current"]), "dev");
}

// ----- contributor side -----------------------------------------------------

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn contributor_commits_own_branch_and_mains_dev_never_master() {
    let fx = two_installs();
    fx.make_participant();
    let master = fx.remote_rev("master").unwrap();
    assert_eq!(
        fx.helper_db
            .get_shared_state(fx.helper_repo)
            .unwrap()
            .shared_role
            .as_deref(),
        Some("contributor")
    );

    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    write(&fx.helper_dir, "docs/server-api/api.md", "# API\n");
    write(&fx.helper_dir, "src/lib.rs", "// code\n");
    let out = fx.sync_helper();
    assert_eq!(out.committed, vec!["api".to_string()]);
    for branch in ["helper-dev", "dev"] {
        assert!(
            fx.remote_file(branch, "docs/todo.md")
                .unwrap()
                .contains("T-500000"),
            "{}",
            branch
        );
        assert_eq!(
            fx.remote_file(branch, "docs/server-api/api.md").as_deref(),
            Some("# API\n"),
            "{}",
            branch
        );
        assert_eq!(
            fx.remote_file(branch, "src/lib.rs"),
            None,
            "code must never travel ({})",
            branch
        );
    }
    assert_eq!(fx.remote_rev("master").unwrap(), master);
    assert!(fx.helper_status().is_none(), "{:?}", fx.helper_status());
    // The local code file is still just an untracked file.
    assert!(g(&fx.helper_dir, &["status", "--porcelain"]).contains("src/"));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn contributor_without_an_own_branch_commits_nothing() {
    let fx = two_installs();
    fx.make_participant();
    fx.helper_db
        .set_autocommit_branch(fx.helper_repo, None)
        .unwrap();
    let dev_before = fx.remote_rev("dev").unwrap();
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    let out = fx.sync_helper();
    assert!(out.committed.is_empty());
    assert_eq!(fx.remote_rev("dev").unwrap(), dev_before);
    assert_eq!(fx.helper_status().as_deref(), Some("no_own_branch"));
    assert!(codes(&out).contains(&Code::SharedNoOwnBranch));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn pending_on_dev_publishes_request_and_receives_approval() {
    let fx = two_installs();
    // The helper sits on `dev` and names it as its branch — the request
    // must still ride out and the approval come back by sync alone.
    g(&fx.helper_dir, &["checkout", "-q", "dev"]);
    fx.helper_db
        .set_autocommit_branch(fx.helper_repo, Some("dev"))
        .unwrap();
    fx.enable_main();
    let before = fx.remote_rev("dev").unwrap();

    let out = fx.sync_helper();
    assert_eq!(fx.helper_status().as_deref(), Some("pending_approval"));
    assert!(codes(&out).contains(&Code::SharedPendingApproval));
    let req = fx.remote_file("dev", ".sdh/requests/helper.json").unwrap();
    assert!(
        req.contains("\"branch\":\"dev\"") || req.contains("\"branch\": \"dev\""),
        "{req}"
    );

    // The owner's sync merges the request into its checkout; approving
    // names `dev` — a participant on dev is legal — and the approval
    // commits + pushes itself to origin/dev.
    fx.sync_main();
    approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
    assert_ne!(fx.remote_rev("dev").unwrap(), before);

    // The next helper sync merges the approval into the checked-out dev —
    // no manual `git pull`: the worktree structure flips to contributor.
    fx.sync_helper();
    assert_eq!(fx.helper_status(), None, "{:?}", fx.helper_status_detail());
    let s = get_repo_structure(&fx.helper_db, Some(&gb()), fx.helper_repo)
        .unwrap()
        .unwrap();
    assert_eq!(s.participants.len(), 1);
    assert_eq!(s.participants[0].login, "helper");
    let worktree_s = std::fs::read_to_string(fx.helper_dir.join(".sdh/project.json")).unwrap();
    assert!(worktree_s.contains("\"helper\""), "{worktree_s}");
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn contributor_without_own_branch_on_dev_receives_merges() {
    let fx = two_installs();
    fx.make_participant();
    fx.helper_db
        .set_autocommit_branch(fx.helper_repo, None)
        .unwrap();
    g(&fx.helper_dir, &["checkout", "-q", "dev"]);

    // The owner publishes a task-file change on dev.
    write(
        &fx.main_dir,
        "docs/todo.md",
        &todo(&["T-000001", "T-500000"]),
    );
    fx.sync_main();
    let remote_dev = fx.remote_rev("dev").unwrap();

    // The merge-only install still receives the change — as a
    // fast-forward, not by publishing anything.
    let out = fx.sync_helper();
    assert!(out.committed.is_empty(), "{:?}", out.committed);
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev);
    assert!(std::fs::read_to_string(fx.helper_dir.join("docs/todo.md"))
        .unwrap()
        .contains("T-000001"));
    // And the remote gained nothing from the helper.
    assert_eq!(fx.remote_rev("dev").unwrap(), remote_dev);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn merge_only_version_file_dirt_does_not_deadlock() {
    let fx = two_installs();
    fx.make_participant();
    fx.helper_db
        .set_autocommit_branch(fx.helper_repo, None)
        .unwrap();
    g(&fx.helper_dir, &["checkout", "-q", "dev"]);

    // Pre-existing residue on the install's own version file (written by
    // an older version, or a second install under the same login that
    // changed it on dev) must reconcile, not deadlock: the incoming tree
    // does not touch it, so the dirt is ignorable.
    write(
        &fx.helper_dir,
        ".sdh/app-versions/helper.json",
        "{\"app_version\":\"9.9.9-dirty\"}\n",
    );

    write(
        &fx.main_dir,
        "docs/todo.md",
        &todo(&["T-000002", "T-500000"]),
    );
    fx.sync_main();
    let remote_dev = fx.remote_rev("dev").unwrap();

    let out = fx.sync_helper();
    assert!(
        !codes(&out).contains(&Code::SharedMergeDeferred),
        "{:?}",
        out.issues
    );
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev);
    assert!(std::fs::read_to_string(fx.helper_dir.join("docs/todo.md"))
        .unwrap()
        .contains("T-000002"));

    // The incoming tree CHANGING the version file (another install under
    // the same login) reconciles the residue and merges too.
    write(
        &fx.helper_dir,
        ".sdh/app-versions/helper.json",
        "{\"app_version\":\"8.8.8-dirty-again\"}\n",
    );
    write(
        &fx.main_dir,
        ".sdh/app-versions/helper.json",
        "{\"app_version\":\"7.7.7\"}\n",
    );
    g(
        &fx.main_dir,
        &["add", "-f", ".sdh/app-versions/helper.json"],
    );
    g(&fx.main_dir, &["commit", "-q", "-m", "same-login version"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    let remote_dev2 = fx.remote_rev("dev").unwrap();
    let out2 = fx.sync_helper();
    assert!(
        !codes(&out2).contains(&Code::SharedMergeDeferred),
        "{:?}",
        out2.issues
    );
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev2);
    // The merge installed the incoming bytes; residue did not block it.
    assert!(
        std::fs::read_to_string(fx.helper_dir.join(".sdh/app-versions/helper.json"))
            .unwrap()
            .contains("7.7.7")
    );

    // The incoming tree DELETING the version file reconciles residue too:
    // the file is restored to HEAD for the merge, then deleted by it.
    write(
        &fx.helper_dir,
        ".sdh/app-versions/helper.json",
        "{\"app_version\":\"6.6.6-dirty-thrice\"}\n",
    );
    g(&fx.main_dir, &["rm", "-q", ".sdh/app-versions/helper.json"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "drop version file"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    let remote_dev3 = fx.remote_rev("dev").unwrap();
    let out3 = fx.sync_helper();
    assert!(
        !codes(&out3).contains(&Code::SharedMergeDeferred),
        "{:?}",
        out3.issues
    );
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev3);
    assert!(!fx.helper_dir.join(".sdh/app-versions/helper.json").exists());

    // Untracked residue under the same path vs an incoming add: the stale
    // copy is dropped so the merge can install the tracked one.
    write(
        &fx.helper_dir,
        ".sdh/app-versions/helper.json",
        "{\"app_version\":\"5.5.5-untracked\"}\n",
    );
    write(
        &fx.main_dir,
        ".sdh/app-versions/helper.json",
        "{\"app_version\":\"4.4.4\"}\n",
    );
    g(
        &fx.main_dir,
        &["add", "-f", ".sdh/app-versions/helper.json"],
    );
    g(&fx.main_dir, &["commit", "-q", "-m", "re-add version file"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    let remote_dev4 = fx.remote_rev("dev").unwrap();
    let out4 = fx.sync_helper();
    assert!(
        !codes(&out4).contains(&Code::SharedMergeDeferred),
        "{:?}",
        out4.issues
    );
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev4);
    assert!(
        std::fs::read_to_string(fx.helper_dir.join(".sdh/app-versions/helper.json"))
            .unwrap()
            .contains("4.4.4")
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn merge_only_foreign_dirt_defers_with_a_note() {
    let fx = two_installs();
    fx.make_participant();
    fx.helper_db
        .set_autocommit_branch(fx.helper_repo, None)
        .unwrap();
    g(&fx.helper_dir, &["checkout", "-q", "dev"]);
    // A shared path beyond the version file is dirty — the merge defers.
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    g(&fx.helper_dir, &["add", "docs/todo.md"]);
    g(&fx.helper_dir, &["commit", "-q", "-m", "helper edit"]);
    write(
        &fx.helper_dir,
        "docs/todo.md",
        &todo(&["T-500000", "T-500001"]),
    );

    write(
        &fx.main_dir,
        "docs/todo.md",
        &todo(&["T-000003", "T-500000"]),
    );
    fx.sync_main();
    let remote_dev = fx.remote_rev("dev").unwrap();

    let out = fx.sync_helper();
    assert!(
        codes(&out).contains(&Code::SharedMergeDeferred),
        "{:?}",
        out.issues
    );
    assert_ne!(g(&fx.helper_dir, &["rev-parse", "dev"]), remote_dev);
}

/// A new commit holding `content` of `path` pushed straight onto
/// `origin/dev`'s tip from the helper clone — the stale writer of the
/// T-000260 scenario (an install that publishes file bytes the shared
/// timeline already superseded). The helper's own checkout is restored
/// to `back` afterwards.
fn push_onto_remote_dev(fx: &TwoInstalls, path: &str, content: &str, back: &str) {
    g(&fx.helper_dir, &["fetch", "-q", "origin"]);
    g(
        &fx.helper_dir,
        &["checkout", "-q", "--detach", "origin/dev"],
    );
    write(&fx.helper_dir, path, content);
    g(&fx.helper_dir, &["add", "-f", path]);
    g(&fx.helper_dir, &["commit", "-q", "-m", "stale writer"]);
    g(&fx.helper_dir, &["push", "-q", "origin", "HEAD:dev"]);
    g(&fx.helper_dir, &["checkout", "-q", back]);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_stale_remote_task_file_is_refused_then_repaired() {
    let fx = two_installs();
    fx.enable_main();

    // v1 is published, then superseded by v2 — the shared timeline
    // knows both states behind the merge-base. The files differ by the
    // TEXT of one row and of the version header — present-vs-present,
    // so a restore is provably stale (a removed row would be T-000255's
    // deletion, never this gate).
    let v1 = "## v1.0.0 \u{2014} alpha\n\n\
            - [ ] T-000001 | first text | 1 | low | open | 2026-10-01\n";
    let v2 = "## v1.0.0 \u{2014} beta\n\n\
            - [ ] T-000001 | second text | 1 | low | open | 2026-10-01\n";
    write(&fx.main_dir, "docs/todo.md", v1);
    fx.sync_main();
    write(&fx.main_dir, "docs/todo.md", v2);
    fx.sync_main();
    let local_tip = g(&fx.main_dir, &["rev-parse", "dev"]);

    // The stale writer restores v1's bytes on a DESCENDANT of the
    // remote tip — the shape merge-ort's `ours == base` shortcut would
    // adopt silently.
    push_onto_remote_dev(&fx, "docs/todo.md", v1, "helper-dev");
    let stale_tip = fx.remote_rev("dev").unwrap();

    let out = fx.sync_main();
    assert!(
        codes(&out).contains(&Code::SharedRemoteFileStale),
        "{:?}",
        out.issues
    );
    assert_eq!(fx.main_status().as_deref(), Some("remote_file_stale"));
    let detail = fx.main_status_detail().unwrap();
    assert!(detail.contains("docs/todo.md"), "{detail}");
    // Local never adopted the stale commit …
    assert_eq!(g(&fx.main_dir, &["rev-parse", "dev"]), local_tip);
    // … and the same pass already repaired the remote: our fresh bytes
    // on top of the stale tip — no force-push, no merge of stale
    // content.
    let remote = fx.remote_file("dev", "docs/todo.md").unwrap();
    assert!(remote.contains("second text"), "{remote}");
    let new_tip = fx.remote_rev("dev").unwrap();
    g(
        &fx.origin,
        &["merge-base", "--is-ancestor", &stale_tip, &new_tip],
    );

    // The next pass fast-forwards onto the repair commit and the
    // verdict clears itself.
    fx.sync_main();
    assert_eq!(fx.main_status(), None);
    assert_eq!(g(&fx.main_dir, &["rev-parse", "dev"]), new_tip);
    assert!(std::fs::read_to_string(fx.main_dir.join("docs/todo.md"))
        .unwrap()
        .contains("second text"));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_remote_entity_level_revert_is_flagged_too() {
    let fx = two_installs();
    fx.enable_main();

    // v1 → v2 edits one row AND adds another. The remote's tip file is
    // neither v1 nor v2: the new row kept, the edited row reverted — a
    // hybrid whose file bytes are new but whose ENTITY state predates
    // the merge-base's own.
    let v1 = todo(&["T-000001"]);
    let v2 = "## v1.0.0 \u{2014} first\n\n\
            - [ ] T-000001 | edited | 1 | low | open | 2026-10-01\n\
            - [ ] T-000009 | task T-000009 | 1 | low | open | 2026-10-01\n";
    let hybrid = "## v1.0.0 \u{2014} first\n\n\
            - [ ] T-000001 | task T-000001 | 1 | low | open | 2026-10-01\n\
            - [ ] T-000009 | task T-000009 | 1 | low | open | 2026-10-01\n";
    write(&fx.main_dir, "docs/todo.md", &v1);
    fx.sync_main();
    write(&fx.main_dir, "docs/todo.md", v2);
    fx.sync_main();
    let local_tip = g(&fx.main_dir, &["rev-parse", "dev"]);

    push_onto_remote_dev(&fx, "docs/todo.md", hybrid, "helper-dev");
    let out = fx.sync_main();
    assert!(
        codes(&out).contains(&Code::SharedRemoteFileStale),
        "{:?}",
        out.issues
    );
    assert_eq!(fx.main_status().as_deref(), Some("remote_file_stale"));
    assert_eq!(g(&fx.main_dir, &["rev-parse", "dev"]), local_tip);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_remote_readd_with_identical_text_is_not_stale() {
    let fx = two_installs();
    fx.enable_main();

    write(&fx.main_dir, "docs/todo.md", &todo(&["T-000001"]));
    fx.sync_main();
    // The file leaves the timeline entirely — a re-add later is never
    // stale (presence/absence stays T-000255's business).
    g(&fx.main_dir, &["rm", "-q", "docs/todo.md"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "drop todo"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);

    push_onto_remote_dev(&fx, "docs/todo.md", &todo(&["T-000001"]), "helper-dev");
    let out = fx.sync_main();
    assert!(
        !codes(&out).contains(&Code::SharedRemoteFileStale),
        "{:?}",
        out.issues
    );
    assert_eq!(fx.main_status(), None);
    assert_eq!(
        g(&fx.main_dir, &["rev-parse", "dev"]),
        fx.remote_rev("dev").unwrap()
    );
    assert!(fx.main_dir.join("docs/todo.md").exists());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_merge_only_install_reports_stale_and_waits_for_the_publisher() {
    let fx = two_installs();
    fx.make_participant();
    fx.helper_db
        .set_autocommit_branch(fx.helper_repo, None)
        .unwrap();
    g(&fx.helper_dir, &["checkout", "-q", "dev"]);

    let v1 = "## v1.0.0 \u{2014} alpha\n\n\
            - [ ] T-000001 | first text | 1 | low | open | 2026-10-01\n";
    let v2 = "## v1.0.0 \u{2014} beta\n\n\
            - [ ] T-000001 | second text | 1 | low | open | 2026-10-01\n";
    write(&fx.main_dir, "docs/todo.md", v1);
    fx.sync_main();
    write(&fx.main_dir, "docs/todo.md", v2);
    fx.sync_main();
    fx.sync_helper(); // the merge-only install receives v2
    let helper_tip = g(&fx.helper_dir, &["rev-parse", "dev"]);

    push_onto_remote_dev(&fx, "docs/todo.md", v1, "dev");
    let stale_tip = fx.remote_rev("dev").unwrap();

    let out = fx.sync_helper();
    assert!(
        codes(&out).contains(&Code::SharedRemoteFileStale),
        "{:?}",
        out.issues
    );
    assert_eq!(fx.helper_status().as_deref(), Some("remote_file_stale"));
    // A merge-only install repairs nothing: the remote tip is still the
    // stale writer's, the local tip never moved.
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "dev"]), helper_tip);
    assert_eq!(fx.remote_rev("dev").unwrap(), stale_tip);

    // The owner syncs — a publishing role — and repairs the remote.
    fx.sync_main();
    assert!(fx
        .remote_file("dev", "docs/todo.md")
        .unwrap()
        .contains("second text"));

    // The helper's next pass receives the repair and the stale verdict
    // clears — only this install's standing `no_own_branch` advisory
    // (it publishes nothing) remains.
    fx.sync_helper();
    assert_eq!(fx.helper_status().as_deref(), Some("no_own_branch"));
    assert_eq!(
        g(&fx.helper_dir, &["rev-parse", "dev"]),
        fx.remote_rev("dev").unwrap()
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn pending_helper_sends_only_its_request_to_mains_dev() {
    let fx = two_installs();
    fx.enable_main();
    let before = fx.remote_rev("dev").unwrap();
    let head_before = g(&fx.helper_dir, &["rev-parse", "HEAD"]);
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    write(&fx.helper_dir, "docs/server-api/api.md", "# API\n");
    // T-000243: a spec file of a pending helper never travels either,
    // whatever the specs flag says.
    write(&fx.helper_dir, "docs/superpowers/specs/p.md", "# p\n");
    let out = fx.sync_helper();

    let changed = g(&fx.origin, &["diff", "--name-only", &before, "dev"]);
    assert_eq!(
        changed.lines().collect::<Vec<_>>(),
        vec![".sdh/app-versions/helper.json", ".sdh/requests/helper.json"]
    );
    assert!(fx
        .remote_file("dev", ".sdh/requests/helper.json")
        .unwrap()
        .contains("helper-dev"));
    assert_eq!(fx.remote_rev("helper-dev"), None);
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(fx.helper_status().as_deref(), Some("pending_approval"));
    assert!(codes(&out).contains(&Code::SharedPendingApproval));
    // Reported once: the next sync raises nothing new.
    assert!(fx.sync_helper().issues.is_empty());
    // The helper joined the project locally from the owner's structure.
    let repo = fx.helper_db.get_repository(fx.helper_repo).unwrap();
    assert_eq!(repo.role.as_deref(), Some("server"));
    assert!(repo.project_id.is_some());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn approval_makes_the_pending_helper_a_contributor() {
    let fx = two_installs();
    fx.make_participant_via_syncs();
    let s = get_repo_structure(&fx.main_db, Some(&gb()), fx.main_repo)
        .unwrap()
        .unwrap();
    assert_eq!(s.participants.len(), 1);
    assert_eq!(s.participants[0].login, "helper");
    assert_eq!(s.participants[0].band_start, 500_000);
    // The request file is gone from main's checkout and from the remote.
    assert!(!fx.main_dir.join(".sdh/requests/helper.json").exists());
    assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
    assert!(list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo)
        .unwrap()
        .is_empty());
    // The helper's leftover request file is cleaned up and its status is clear.
    assert!(!fx.helper_dir.join(".sdh/requests/helper.json").exists());
    assert_eq!(fx.helper_status(), None);
}

// ----- statuses ---------------------------------------------------------------

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn protected_branch_push_is_reported_once() {
    let fx = two_installs();
    fx.make_participant();
    // An `update` hook decides per ref (a pre-receive hook would decline
    // every ref of the push at once).
    let hook = fx.origin.join("hooks/update");
    fs::write(
            &hook,
            "#!/bin/sh\nif [ \"$1\" = \"refs/heads/dev\" ]; then\n  echo \"error: GH006: Protected branch update failed for $1\" >&2\n  exit 1\nfi\nexit 0\n",
        )
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let dev_before = fx.remote_rev("dev").unwrap();

    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    let first = fx.sync_helper();
    assert_eq!(fx.helper_status().as_deref(), Some("push_rejected"));
    // The UI names the branch the push was refused on (T-000223).
    let detail: serde_json::Value =
        serde_json::from_str(&fx.helper_status_detail().unwrap()).unwrap();
    assert_eq!(detail["branch"], "dev");
    assert!(detail["message"].as_str().unwrap().contains("GH006"));
    assert_eq!(
        codes(&first)
            .iter()
            .filter(|c| **c == Code::SharedPushRejected)
            .count(),
        1,
        "{:?}",
        first.issues
    );
    assert!(first
        .issues
        .iter()
        .any(|i| i.detail.as_deref().is_some_and(|d| d.contains("GH006"))));
    // The own branch still went through; main's dev did not move.
    assert!(fx.remote_file("helper-dev", "docs/todo.md").is_some());
    assert_eq!(fx.remote_rev("dev").unwrap(), dev_before);

    let second = fx.sync_helper();
    assert!(
        !codes(&second).contains(&Code::SharedPushRejected),
        "toast on appearance only: {:?}",
        second.issues
    );
    assert_eq!(fx.helper_status().as_deref(), Some("push_rejected"));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
/// T-000248: a clean divergence of the CURRENT branch merges itself in
/// the same pass — no `needs_manual_merge`, no Merge button. T-000256:
/// the publication onto origin/dev is shared-only — the private source
/// file stays local; a repeated pass stays a no-op.
fn diverged_current_branch_auto_merges_without_the_button() {
    let fx = two_installs();
    fx.enable_main();
    fx.sync_helper(); // pending: pushes its request to origin/dev
                      // Main commits code locally, unpushed.
    write(&fx.main_dir, "src.rs", "fn main() {}\n");
    g(&fx.main_dir, &["add", "src.rs"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "code"]);
    let out = fx.sync_main();
    assert_eq!(fx.main_status(), None);
    assert_eq!(fx.main_status_detail(), None);
    assert!(out
        .issues
        .iter()
        .all(|i| i.code != Code::SharedNeedsManualMerge));
    // The merge counts as this pass's commit even with no sync commit.
    assert!(out.committed.contains(&"api".to_string()));
    // The merge commit on the checked-out dev has two parents and both
    // sides' files; phase B pushed it in the same pass.
    let parents = g(&fx.main_dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "expected a merge commit: {}",
        parents
    );
    assert!(fx.main_dir.join(".sdh/requests/helper.json").exists());
    // T-000256: the merge carries the private file locally, but the
    // publication is shared-only — `src.rs` stays off the remote until
    // the owner pushes dev themselves. The shared request does ride.
    assert!(fx.remote_file("dev", "src.rs").is_none());
    assert!(fx.remote_file("dev", ".sdh/requests/helper.json").is_some());

    // The button agrees nothing is left, and the next pass merges again.
    let res = merge_shared_upstream(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert_eq!(res.outcome, "up_to_date");
    let merges_before = g(&fx.main_dir, &["rev-list", "--merges", "--count", "HEAD"]);
    fx.sync_main();
    assert_eq!(fx.main_status(), None);
    assert_eq!(
        g(&fx.main_dir, &["rev-list", "--merges", "--count", "HEAD"]),
        merges_before,
        "a repeated sync must not create a second merge"
    );
}

/// T-000248: a REAL conflict on the current branch keeps the manual
/// gate — the sync's merge attempt is aborted and verified restored
/// (HEAD, index, bytes), the status names the conflicting file, and the
/// Merge button reports the same conflict. A hand-resolved merge then
/// converges on the next sync.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn conflicting_edit_on_current_branch_keeps_the_manual_gate() {
    let fx = two_installs();
    fx.enable_main();
    write(&fx.main_dir, "src.rs", "fn main() { /* base */ }\n");
    g(&fx.main_dir, &["add", "src.rs"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "base code"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    // The remote side edits the same line (stands in for the helper).
    g(&fx.helper_dir, &["fetch", "-q", "origin", "dev"]);
    g(
        &fx.helper_dir,
        &["checkout", "-q", "-B", "dev", "FETCH_HEAD"],
    );
    write(&fx.helper_dir, "src.rs", "fn main() { /* helper */ }\n");
    g(&fx.helper_dir, &["add", "src.rs"]);
    g(&fx.helper_dir, &["commit", "-q", "-m", "helper code"]);
    g(&fx.helper_dir, &["push", "-q", "origin", "dev"]);
    // Main edits the same line without pushing.
    write(&fx.main_dir, "src.rs", "fn main() { /* owner */ }\n");
    g(&fx.main_dir, &["add", "src.rs"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "owner code"]);
    let head_before = g(&fx.main_dir, &["rev-parse", "HEAD"]);
    let src_before = fs::read_to_string(fx.main_dir.join("src.rs")).unwrap();

    let out = fx.sync_main();
    assert_eq!(fx.main_status().as_deref(), Some("needs_manual_merge"));
    let detail = out
        .issues
        .iter()
        .find(|i| i.code == Code::SharedNeedsManualMerge)
        .and_then(|i| i.detail.clone())
        .unwrap_or_default();
    assert!(
        detail.contains("src.rs"),
        "the issue names the conflicting file: {}",
        detail
    );
    // Verified restored: same HEAD, no MERGE_HEAD, clean index, original
    // bytes.
    assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), head_before);
    assert!(!fx.main_dir.join(".git/MERGE_HEAD").exists());
    g(&fx.main_dir, &["diff", "--cached", "--quiet"]);
    assert_eq!(
        fs::read_to_string(fx.main_dir.join("src.rs")).unwrap(),
        src_before
    );

    // The button reports the same conflict and restores the same way.
    let res = merge_shared_upstream(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert_eq!(res.outcome, "conflict");
    assert!(res.files.iter().any(|f| f == "src.rs"), "{:?}", res.files);
    assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), head_before);
    assert!(!fx.main_dir.join(".git/MERGE_HEAD").exists());
    assert_eq!(
        fs::read_to_string(fx.main_dir.join("src.rs")).unwrap(),
        src_before
    );

    // The user resolves it by hand; the next sync clears everything.
    let m = g_may_fail(&fx.main_dir, &["merge", "origin/dev"]);
    assert!(
        !m.status.success(),
        "expected the manual merge to conflict too"
    );
    write(&fx.main_dir, "src.rs", "fn main() { /* union */ }\n");
    g(&fx.main_dir, &["add", "src.rs"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "resolve src.rs"]);
    let dev_before = fx.remote_rev("dev").unwrap();
    fx.sync_main();
    assert_eq!(fx.main_status(), None);
    assert_eq!(fx.main_status_detail(), None);
    // T-000256: the resolved PRIVATE file stays local — the remote keeps
    // the helper's copy until the owner pushes dev themselves. The union
    // holds in the owner's tree, and the remote only ever moved forward.
    assert_eq!(
        fs::read_to_string(fx.main_dir.join("src.rs")).unwrap(),
        "fn main() { /* union */ }\n"
    );
    assert_eq!(
        fx.remote_file("dev", "src.rs").as_deref(),
        Some("fn main() { /* helper */ }\n")
    );
    let new_dev = fx.remote_rev("dev").unwrap();
    g(
        &fx.origin,
        &["merge-base", "--is-ancestor", &dev_before, &new_dev],
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn untrusted_structure_sets_a_status_and_commits_nothing() {
    let fx = two_installs();
    // A structure that names somebody else as the repo owner.
    write(
        &fx.main_dir,
        ".sdh/project.json",
        r#"{"format":1,"project":{"name":"Acme","type":"standard"},"main":{"login":"Mallory","dev_branch":"dev"},"repos":[{"github":"Owner/api","role":"server"}],"microservices":[],"participants":[]}"#,
    );
    g(&fx.main_dir, &["add", ".sdh"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "structure"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    let dev_before = fx.remote_rev("dev").unwrap();
    let head_before = g(&fx.helper_dir, &["rev-parse", "HEAD"]);

    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    let out = fx.sync_helper();
    assert_eq!(fx.helper_status().as_deref(), Some("shared_untrusted"));
    // The reason is kept for the UI line.
    assert!(fx
        .helper_status_detail()
        .is_some_and(|d| d.contains("main is not the repo owner")));
    let issue = out
        .issues
        .iter()
        .find(|i| i.code == Code::SharedUntrusted)
        .unwrap();
    assert!(issue.detail.is_some());
    assert!(out.committed.is_empty());
    assert_eq!(fx.remote_rev("dev").unwrap(), dev_before);
    assert_eq!(fx.remote_rev("helper-dev"), None);
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "HEAD"]), head_before);
    // The repo did not join anything locally.
    assert!(fx
        .helper_db
        .get_repository(fx.helper_repo)
        .unwrap()
        .project_id
        .is_none());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn no_login_marks_a_shared_repo_and_skips_it() {
    let fx = two_installs();
    fx.enable_main();
    fx.main_db.delete_setting("github_login").unwrap();
    let out = fx.sync_main();
    assert_eq!(fx.main_status().as_deref(), Some("shared_no_login"));
    assert!(codes(&out).contains(&Code::SharedNoLogin));
    assert!(fx.sync_main().issues.is_empty());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_repo_that_stops_being_shared_becomes_ordinary_again() {
    let fx = two_installs();
    fx.make_participant();
    assert!(is_shared_repo(&fx.helper_db, fx.helper_repo));
    // The owner removes the structure from the remote.
    g(&fx.main_dir, &["rm", "-q", "-r", ".sdh"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "unshare"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    fx.sync_helper();
    let st = fx.helper_db.get_shared_state(fx.helper_repo).unwrap();
    assert_eq!(st.shared_role, None);
    assert!(!is_shared_repo(&fx.helper_db, fx.helper_repo));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn phase_a_leaves_ordinary_repos_alone() {
    let fx = two_installs();
    let sync = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
    assert!(sync.handled.is_empty());
    let out = sync.finish(&fx.main_db, Some(&gb()));
    assert!(out.issues.is_empty());
    assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
}

// ----- switching on and off ----------------------------------------------------

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn preflight_finds_a_user_section_line_and_enable_removes_exactly_it() {
    let fx = two_installs();
    write(
            &fx.main_dir,
            ".gitignore",
            "node_modules\ndocs/todo.md\ntarget\n# --- solo-dev-hub:begin ---\ndocs/done.md\n# --- solo-dev-hub:end ---\n",
        );
    let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert_eq!(
        pre.blocking_lines,
        vec![IgnoreLine {
            line_no: 2,
            text: "docs/todo.md".into()
        }],
        "the managed block's own lines are not reported"
    );
    assert!(!pre.missing_project && !pre.missing_dev_branch);

    let err = enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap_err();
    assert!(err.contains("ignore"), "{}", err);
    assert!(
        !fx.main_db
            .get_shared_state(fx.main_repo)
            .unwrap()
            .shared_mode
    );

    enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, true).unwrap();
    assert_eq!(
            fs::read_to_string(fx.main_dir.join(".gitignore")).unwrap(),
            "node_modules\ntarget\n# --- solo-dev-hub:begin ---\ndocs/done.md\n# --- solo-dev-hub:end ---\n"
        );
    let st = fx.main_db.get_shared_state(fx.main_repo).unwrap();
    assert!(st.shared_mode);
    assert_eq!(st.shared_role.as_deref(), Some("main"));
    assert!(fx.main_dir.join(".sdh/project.json").exists());
    assert!(g(&fx.main_dir, &["config", "--local", "merge.sdh.driver"]).contains("--merge-driver"));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn preflight_flags_a_missing_project_and_dev_branch_and_enable_refuses() {
    let fx = two_installs();
    fx.main_db
        .set_autocommit_branch(fx.main_repo, None)
        .unwrap();
    fx.main_db
        .assign_repository(fx.main_repo, None, None)
        .unwrap();
    let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(pre.missing_project && pre.missing_dev_branch);
    assert!(enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, true).is_err());
    assert!(
        !fx.main_db
            .get_shared_state(fx.main_repo)
            .unwrap()
            .shared_mode
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn enable_refuses_a_repo_owned_by_somebody_else() {
    let fx = two_installs();
    assert!(enable_shared_mode(&fx.helper_db, &gb(), fx.helper_repo, true).is_err());
    assert!(
        !fx.helper_db
            .get_shared_state(fx.helper_repo)
            .unwrap()
            .shared_mode
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn disable_deletes_the_structure_and_commits_and_pushes_it() {
    let fx = two_installs();
    fx.make_participant();
    assert!(fx.remote_file("dev", ".sdh/project.json").is_some());
    let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(res.pushed, "{:?}", res);
    assert!(!fx.main_dir.join(".sdh").exists());
    assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
    assert_eq!(
        g(&fx.main_dir, &["log", "-1", "--format=%s"]),
        "chore(sdh-sync): remove shared project structure"
    );
    let st = fx.main_db.get_shared_state(fx.main_repo).unwrap();
    assert!(!st.shared_mode && st.shared_role.is_none());
    // The repo is ordinary now: the shared pass ignores it.
    assert!(run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id))
        .handled
        .is_empty());
}

/// T-000324: every transfer of `f` ran under the owner's SDH account and
/// for this repository.
fn owner_transfers<T>(fx: &TwoInstalls, f: impl FnOnce() -> T) -> (T, Vec<String>) {
    let (result, calls) = git_sync::github::seam::record(f);
    for call in &calls {
        assert_eq!(call.login.as_deref(), Some("owner"), "{call:?}");
        assert_eq!(call.binding, Some((fx.main_repo, "Owner/api".into())));
    }
    (result, calls.into_iter().map(|c| c.operation).collect())
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn disable_and_its_retry_transfer_under_the_sdh_account() {
    use crate::{git_sync::github::seam, sync::topology::remote_req::change_pat};
    let fx = two_installs();
    fx.make_participant();
    let db = &fx.main_db;

    // No token: the deletion is committed here and waits to be sent.
    change_pat(db, true, || Ok(())).unwrap();
    let (res, calls) = seam::record(|| disable_shared_mode(db, &gb(), fx.main_repo));
    let res = res.unwrap();
    assert!(!res.pushed && res.note.unwrap().contains("Auth: "));
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(!db.get_shared_state(fx.main_repo).unwrap().shared_mode);
    assert!(!fx.main_dir.join(".sdh").exists());
    assert!(fx.remote_file("dev", ".sdh/project.json").is_some());
    assert!(ss::read_shared_import(db, fx.main_repo).disabling.is_some());

    change_pat(db, false, || Ok(())).unwrap();
    let (_, calls) = owner_transfers(&fx, || sync_once(db));
    assert_eq!(calls, ["fetch", "push"]);
    for branch in ["dev", "helper-dev"] {
        assert_eq!(fx.remote_file(branch, ".sdh/project.json"), None);
    }
    assert!(ss::read_shared_import(db, fx.main_repo).disabling.is_none());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn disable_with_a_token_transfers_under_the_sdh_account() {
    let fx = two_installs();
    fx.enable_main();
    let (res, calls) = owner_transfers(&fx, || {
        disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap()
    });
    assert!(res.pushed, "{res:?}");
    assert_eq!(calls, ["fetch", "push"]);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_held_activation_publishes_the_version_under_the_sdh_account() {
    let fx = two_installs();
    fx.make_participant();
    let _version = maintenance::fixture_writer_version_guard("99.0.0");
    let (_, calls) = owner_transfers(&fx, || {
        let mut sync = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
        let pass = &mut sync.passes[0];
        pass.halt = true;
        pass.activation_hold = true;
        sync.finish(&fx.main_db, Some(&gb()))
    });
    assert_eq!(calls, ["fetch", "push"]);
    let version = fx
        .remote_file("dev", &app_version_rel_path("Owner"))
        .unwrap();
    assert!(version.contains("99.0.0"), "{version}");
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn disable_from_another_branch_plumbs_the_deletion_into_dev() {
    let fx = two_installs();
    fx.enable_main();
    g(&fx.main_dir, &["checkout", "-q", "-b", "feature"]);
    let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(res.pushed, "{:?}", res);
    assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
    assert_eq!(g(&fx.main_dir, &["branch", "--show-current"]), "feature");
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn accept_new_main_branch_clears_the_pin_and_status() {
    let fx = two_installs();
    fx.make_participant();
    let v = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
    assert_eq!(v.pinned_dev_branch.as_deref(), Some("dev"));
    // Refused while the status is not a changed dev branch.
    assert!(accept_new_main_branch(&fx.helper_db, fx.helper_repo).is_err());
    fx.helper_db
        .set_shared_status_with_detail(
            fx.helper_repo,
            Some("shared_untrusted"),
            Some("main is not the repo owner"),
        )
        .unwrap();
    assert!(accept_new_main_branch(&fx.helper_db, fx.helper_repo).is_err());
    // Refused on the owner's own install.
    fx.main_db
        .set_shared_status_with_detail(
            fx.main_repo,
            Some("shared_untrusted"),
            Some("dev_branch_changed:dev\u{2192}next"),
        )
        .unwrap();
    assert!(accept_new_main_branch(&fx.main_db, fx.main_repo).is_err());
    fx.helper_db
        .set_shared_status_with_detail(
            fx.helper_repo,
            Some("shared_untrusted"),
            Some("dev_branch_changed:dev\u{2192}next"),
        )
        .unwrap();
    accept_new_main_branch(&fx.helper_db, fx.helper_repo).unwrap();
    assert_eq!(
        ss::read_shared_import(&fx.helper_db, fx.helper_repo).pinned_dev_branch,
        None
    );
    assert_eq!(fx.helper_status(), None);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn join_requests_are_listed_for_the_owner() {
    let fx = two_installs();
    fx.enable_main();
    fx.sync_helper();
    fx.sync_main();
    let reqs = list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo).unwrap();
    assert_eq!(
        reqs,
        vec![JoinRequest {
            login: "helper".into(),
            branch: "helper-dev".into()
        }]
    );
    // Only the owner can approve.
    assert!(approve_join_request(&fx.helper_db, Some(&gb()), fx.helper_repo, "helper").is_err());
    // A pending helper sees the owner's structure from the remote refs.
    let s = get_repo_structure(&fx.helper_db, Some(&gb()), fx.helper_repo)
        .unwrap()
        .unwrap();
    assert_eq!(s.main.login, "Owner");
}

// ----- plumbing rules --------------------------------------------------------------

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn plumbing_is_a_three_way_copy_for_other_shared_files() {
    let fx = two_installs();
    fx.make_participant();
    // Both branches start with an api contract.
    write(&fx.helper_dir, "docs/server-api/api.md", "# v1\n");
    fx.sync_helper();
    fx.sync_main();
    assert_eq!(
        fs::read_to_string(fx.main_dir.join("docs/server-api/api.md")).unwrap(),
        "# v1\n"
    );
    // The helper changes it; main did not touch it: main's push must not
    // revert the helper's branch to main's stale copy.
    write(&fx.helper_dir, "docs/server-api/api.md", "# v2 by helper\n");
    fx.sync_helper();
    fx.sync_main();
    assert_eq!(
        fx.remote_file("helper-dev", "docs/server-api/api.md")
            .as_deref(),
        Some("# v2 by helper\n")
    );
    // Main changes it later: that change reaches the helper's branch.
    write(&fx.main_dir, "docs/server-api/api.md", "# v3 by main\n");
    fx.sync_main();
    assert_eq!(
        fx.remote_file("helper-dev", "docs/server-api/api.md")
            .as_deref(),
        Some("# v3 by main\n")
    );
    // Main deletes it: the deletion reaches the helper's branch too.
    fs::remove_file(fx.main_dir.join("docs/server-api/api.md")).unwrap();
    fx.sync_main();
    assert_eq!(fx.remote_file("helper-dev", "docs/server-api/api.md"), None);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn rule_marker_files_never_travel_with_the_skills_folder() {
    let fx = two_installs();
    fx.enable_main();
    write(&fx.main_dir, "docs/sdh_skills/sdh-x.md", "# rule\n");
    write(&fx.main_dir, "docs/sdh_skills/sdh-x.md.approved", "");
    write(&fx.main_dir, "docs/sdh_skills/sdh-x.md.conflict", "");
    fx.sync_main();
    assert!(fx.remote_file("dev", "docs/sdh_skills/sdh-x.md").is_some());
    assert_eq!(
        fx.remote_file("dev", "docs/sdh_skills/sdh-x.md.approved"),
        None
    );
    assert_eq!(
        fx.remote_file("dev", "docs/sdh_skills/sdh-x.md.conflict"),
        None
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn contributors_never_commit_the_skills_folder() {
    let fx = two_installs();
    fx.make_participant();
    write(&fx.helper_dir, "docs/sdh_skills/sdh-y.md", "# rule\n");
    fx.sync_helper();
    assert_eq!(
        fx.remote_file("helper-dev", "docs/sdh_skills/sdh-y.md"),
        None
    );
    assert_eq!(fx.remote_file("dev", "docs/sdh_skills/sdh-y.md"), None);
}

// ----- T-000243: docs/superpowers/ in the shared set -----------------------

/// Preflight treats the rules that hide the specs folder exactly per the
/// specs flag: while specs are shared they are blockers a user must confirm
/// to remove; opted out, the folder is not a shared path and its rules are
/// the user's own business. A rule of the managed block is never reported.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn preflight_treats_superpowers_rules_per_the_specs_flag() {
    let fx = two_installs();
    // A user rule like this repo's own `superpowers/`: it hides
    // docs/superpowers/ without naming it.
    write(&fx.main_dir, ".gitignore", "superpowers/\n");
    let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert_eq!(
        pre.blocking_lines,
        vec![IgnoreLine {
            line_no: 1,
            text: "superpowers/".into()
        }],
        "while specs are shared, a rule hiding the folder blocks them"
    );
    // The direct spelling is diagnosed the same way.
    write(&fx.main_dir, ".gitignore", "docs/superpowers/\n");
    let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert_eq!(
        pre.blocking_lines,
        vec![IgnoreLine {
            line_no: 1,
            text: "docs/superpowers/".into()
        }]
    );

    // Opted out: the very same rules are no blockers and are not offered
    // for removal — the folder is meant to stay ignored.
    fx.main_db
        .set_repo_share_specs(fx.main_repo, false)
        .unwrap();
    let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(pre.blocking_lines.is_empty(), "{:?}", pre.blocking_lines);
    // And back on, they are blockers again (diagnosed, never auto-removed).
    fx.main_db.set_repo_share_specs(fx.main_repo, true).unwrap();
    let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert_eq!(pre.blocking_lines.len(), 1);

    // A managed-only rule is the sync's own business, not the user's.
    write(
        &fx.main_dir,
        ".gitignore",
        "# --- solo-dev-hub:begin ---\ndocs/superpowers/\n# --- solo-dev-hub:end ---\n",
    );
    let pre = shared_mode_preflight(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(pre.blocking_lines.is_empty(), "{:?}", pre.blocking_lines);
}

/// Part 1: while the policy shares specs, they travel both ways — the
/// owner's specs, plans and HTML mockups reach the contributor, the
/// contributor's own specs reach the owner, and two sides adding different
/// spec files both survive (no merge driver, different files never collide).
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn specs_travel_between_owner_and_contributor_while_shared() {
    let fx = two_installs();
    fx.make_participant();

    // Owner -> contributor: a spec, a plan and an HTML mockup.
    write(&fx.main_dir, "docs/superpowers/specs/x.md", "# spec\n");
    write(&fx.main_dir, "docs/superpowers/plans/p.md", "# plan\n");
    write(
        &fx.main_dir,
        "docs/superpowers/mockups/m.html",
        "<html><body>mock</body></html>\n",
    );
    fx.sync_main();
    for branch in ["dev", "helper-dev"] {
        for path in [
            "docs/superpowers/specs/x.md",
            "docs/superpowers/plans/p.md",
            "docs/superpowers/mockups/m.html",
        ] {
            assert!(
                fx.remote_file(branch, path).is_some(),
                "{} lacks {}",
                branch,
                path
            );
        }
    }
    fx.sync_helper();
    assert!(fx.helper_dir.join("docs/superpowers/specs/x.md").is_file());
    assert!(fx
        .helper_dir
        .join("docs/superpowers/mockups/m.html")
        .is_file());

    // Contributor -> owner: its own spec travels back.
    write(
        &fx.helper_dir,
        "docs/superpowers/specs/helper.md",
        "# helper spec\n",
    );
    fx.sync_helper();
    fx.sync_main();
    assert!(fx
        .main_dir
        .join("docs/superpowers/specs/helper.md")
        .is_file());

    // Two sides add DIFFERENT spec files: both survive everywhere.
    write(&fx.main_dir, "docs/superpowers/specs/mine.md", "# mine\n");
    write(
        &fx.helper_dir,
        "docs/superpowers/specs/theirs.md",
        "# theirs\n",
    );
    fx.sync_main();
    fx.sync_helper();
    fx.sync_main();
    fx.sync_helper();
    for branch in ["dev", "helper-dev"] {
        for path in [
            "docs/superpowers/specs/mine.md",
            "docs/superpowers/specs/theirs.md",
        ] {
            assert!(
                fx.remote_file(branch, path).is_some(),
                "{} lacks {}",
                branch,
                path
            );
        }
    }
    assert!(fx
        .main_dir
        .join("docs/superpowers/specs/theirs.md")
        .is_file());
    // The helper committed `theirs.md` while origin/helper-dev had already
    // taken main's plumbed `mine.md` commit, so its own branch diverged.
    // T-000248: the last `sync_helper` above merged that clean divergence
    // itself (the earlier pass deferred while theirs.md was uncommitted) —
    // no status, no Merge button.
    assert_eq!(fx.helper_status(), None);
    assert_eq!(fx.helper_status_detail(), None);
    // Two sides adding DIFFERENT spec files: the merge keeps both (specs
    // carry no merge driver; different files never collide).
    assert!(fx
        .helper_dir
        .join("docs/superpowers/specs/mine.md")
        .is_file());
    assert!(fx
        .helper_dir
        .join("docs/superpowers/specs/theirs.md")
        .is_file());
    // The button agrees there is nothing left to merge.
    let res = merge_shared_upstream(&fx.helper_db, &gb(), fx.helper_repo).unwrap();
    assert_eq!(res.outcome, "up_to_date");
    // The helper's auto-merge commit is signed as a participant (D4) —
    // `participants_activity` reads that trailer.
    let body = g(
        &fx.helper_dir,
        &["log", "--merges", "-1", "--format=%B", "helper-dev"],
    );
    assert!(
        body.contains("SDH-Participant: helper"),
        "the auto-merge carries the participant trailer: {}",
        body
    );
    fx.sync_helper();
    assert_eq!(fx.helper_status(), None);
    // After the auto-merge both files live on every branch.
    for branch in ["dev", "helper-dev"] {
        for path in [
            "docs/superpowers/specs/mine.md",
            "docs/superpowers/specs/theirs.md",
        ] {
            assert!(fx.remote_file(branch, path).is_some());
        }
    }
}

/// Part 2, the owner's case: opting out BEFORE the first specs commit keeps
/// the folder out of the transport on both installs — nothing under
/// docs/superpowers/ reaches origin/dev or the participant branch, while
/// todo keeps travelling and no file is ever tracked.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn specs_opted_out_before_the_first_commit_never_leave_the_install() {
    let fx = two_installs();
    // The owner's choice is stored before sharing is even enabled.
    fx.main_db
        .set_repo_share_specs(fx.main_repo, false)
        .unwrap();
    // T-000243 review: the spec files of both installs exist BEFORE the
    // structure / join syncs, so the first syncs of the transport run over
    // pre-existing files (a bug exposing them at the first render or commit
    // is caught here, not only by files written later).
    write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
    write(&fx.helper_dir, "docs/superpowers/specs/y.md", "# y\n");
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    fx.make_participant();
    // ... and is published in the trusted structure the helper accepts.
    assert!(fx
        .remote_file("dev", ".sdh/project.json")
        .unwrap()
        .contains("\"share_specs\": false"));

    fx.sync_main();
    fx.sync_helper();
    fx.sync_main();

    for branch in ["dev", "helper-dev"] {
        for path in ["docs/superpowers/specs/x.md", "docs/superpowers/specs/y.md"] {
            assert_eq!(
                fx.remote_file(branch, path),
                None,
                "{} must not carry {}",
                branch,
                path
            );
        }
        // The contributor-mode backbone is untouched by the flag.
        assert!(fx
            .remote_file(branch, "docs/todo.md")
            .unwrap()
            .contains("T-500000"));
    }
    // Never tracked on either clone.
    assert!(g(&fx.main_dir, &["ls-files", "--", "docs/superpowers/"])
        .trim()
        .is_empty());
    assert!(g(&fx.helper_dir, &["ls-files", "--", "docs/superpowers/"])
        .trim()
        .is_empty());
    // The helper's own database still says the default on: the accepted
    // structure overrode it before any path was computed.
    assert!(
        fx.helper_db
            .get_shared_state(fx.helper_repo)
            .unwrap()
            .share_specs
    );
}

/// Part 2, off AFTER specs were committed: the files stay tracked, local
/// edits stay visible modifications, the history stays reachable — and no
/// NEW SDH commit carries the folder on the current branch or a recipient
/// branch, for either role. On resumes sharing.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn off_keeps_committed_specs_tracked_and_out_of_new_sync_commits() {
    let fx = two_installs();
    fx.make_participant();
    write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
    fx.sync_main();
    assert!(fx
        .remote_file("dev", "docs/superpowers/specs/x.md")
        .is_some());
    fx.sync_helper();
    assert!(fx.helper_dir.join("docs/superpowers/specs/x.md").is_file());

    // The owner opts out and edits the file.
    fx.main_db
        .set_repo_share_specs(fx.main_repo, false)
        .unwrap();
    write(
        &fx.main_dir,
        "docs/superpowers/specs/x.md",
        "# x edited by owner\n",
    );
    fx.sync_main();
    // Tracked (off never untracks) and visibly modified, but carried by no
    // new commit: a plain work-tree modification, nothing staged. (`g()`
    // trims the leading space of a porcelain line, so judge via diff.)
    assert_eq!(
        g(&fx.main_dir, &["ls-files", "--", "docs/superpowers/"]).trim(),
        "docs/superpowers/specs/x.md"
    );
    assert_eq!(
        g(
            &fx.main_dir,
            &["diff", "--name-only", "--", "docs/superpowers/"]
        ),
        "docs/superpowers/specs/x.md",
        "the edit stays a visible local modification"
    );
    assert_eq!(
        g(
            &fx.main_dir,
            &["diff", "--cached", "--name-only", "--", "docs/superpowers/"]
        ),
        "",
        "nothing under the folder is staged into a new commit"
    );
    // The edit reached no NEW commit, on the current branch (dev) or the
    // participant branch (helper-dev).
    for branch in ["dev", "helper-dev"] {
        assert_eq!(
            fx.remote_file(branch, "docs/superpowers/specs/x.md")
                .as_deref(),
            Some("# x\n"),
            "{} must keep the last shared version",
            branch
        );
    }
    // The history of the file is intact.
    assert!(g(
        &fx.main_dir,
        &["log", "--oneline", "--", "docs/superpowers/"]
    )
    .contains("sdh-sync"));

    // The contributor accepts the opt-out from the structure; its own edit
    // stays local too, while todo keeps travelling.
    fx.sync_helper();
    write(
        &fx.helper_dir,
        "docs/superpowers/specs/x.md",
        "# x edited by helper\n",
    );
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500001"]));
    fx.sync_helper();
    for branch in ["helper-dev", "dev"] {
        assert_eq!(
            fx.remote_file(branch, "docs/superpowers/specs/x.md")
                .as_deref(),
            Some("# x\n")
        );
    }
    assert!(fx
        .remote_file("helper-dev", "docs/todo.md")
        .unwrap()
        .contains("T-500001"));

    // On resumes sharing: the owner's edit finally travels. One more OFF
    // sync first, so dev is up to date with the helper's todo plumb — a
    // dirty specs file is outside the off pathspec, so the fast-forward
    // runs and leaves the work-tree edit alone (the incoming commit never
    // touched the file).
    fx.sync_main();
    assert_eq!(
        fx.remote_file("dev", "docs/superpowers/specs/x.md")
            .as_deref(),
        Some("# x\n"),
        "the off sync still carries no specs"
    );
    fx.main_db.set_repo_share_specs(fx.main_repo, true).unwrap();
    fx.sync_main();
    assert_eq!(
        fx.remote_file("dev", "docs/superpowers/specs/x.md")
            .as_deref(),
        Some("# x edited by owner\n")
    );
}

/// A specs commit created while the policy was ON but not yet pushed stays
/// ours after the owner opts out: the branch is judged by the historical
/// SDH allow-list, not by the current send set, so the pending commit is
/// pushed as it is (off filters future commits only).
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_unsent_specs_commit_made_while_on_is_still_ours_after_off() {
    let fx = two_installs();
    fx.make_participant();
    // The push of the participant branch is refused: main's plumbed commit
    // carrying a spec stays local (created, not yet sent).
    let hook = block_pushes_to(&fx, "refs/heads/helper-dev");
    write(&fx.main_dir, "docs/superpowers/specs/x.md", "# x\n");
    fx.sync_main();
    assert_eq!(
        fx.remote_file("helper-dev", "docs/superpowers/specs/x.md"),
        None
    );
    fs::remove_file(&hook).unwrap();

    // The owner opts out; the already-created commit is not filtered away.
    fx.main_db
        .set_repo_share_specs(fx.main_repo, false)
        .unwrap();
    fx.sync_main();
    assert_eq!(
        fx.remote_file("helper-dev", "docs/superpowers/specs/x.md")
            .as_deref(),
        Some("# x\n")
    );
}

/// A missing (or empty) specs folder on either side is a successful no-op —
/// no "pathspec did not match" — and a first file then travels normally.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_missing_specs_folder_is_a_noop_and_new_files_then_travel() {
    let fx = two_installs();
    fx.make_participant();
    // No specs folder on either side: both syncs are clean no-ops for the
    // folder — no "pathspec did not match", no bogus commit. (The first
    // owner sync after `make_participant` still plumbs the shared
    // structure into the participant branch, an ordinary transport step
    // that has nothing to do with specs, so `committed` is not asserted.)
    let out = fx.sync_main();
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    for branch in ["dev", "helper-dev"] {
        assert!(
            g(&fx.origin, &["ls-tree", "-r", "--name-only", branch])
                .lines()
                .all(|l| !l.starts_with("docs/superpowers/")),
            "{} carries specs without the folder existing",
            branch
        );
    }
    let out = fx.sync_helper();
    assert!(out.issues.is_empty(), "{:?}", out.issues);

    write(
        &fx.helper_dir,
        "docs/superpowers/specs/first.md",
        "# first\n",
    );
    fx.sync_helper();
    fx.sync_main();
    assert!(fx
        .main_dir
        .join("docs/superpowers/specs/first.md")
        .is_file());
}

// ----- review round: guards, classifier, throttles ------------------------------

fn block_pushes_to(fx: &TwoInstalls, refname: &str) -> PathBuf {
    let hook = fx.origin.join("hooks/update");
    fs::write(
            &hook,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"{}\" ]; then\n  echo \"error: GH006: Protected branch update failed for $1\" >&2\n  exit 1\nfi\nexit 0\n",
                refname
            ),
        )
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    hook
}

#[test]
fn net_slot_throttles_each_kind_and_repo_separately() {
    let dir = tempfile::TempDir::new().unwrap();
    let long = Duration::from_secs(3600);
    assert!(net_slot(NetKind::Fetch, 1, dir.path(), long));
    assert!(!net_slot(NetKind::Fetch, 1, dir.path(), long));
    // another kind, another repo, and a zero interval are independent
    assert!(net_slot(NetKind::Push, 1, dir.path(), long));
    assert!(net_slot(NetKind::Fetch, 2, dir.path(), long));
    assert!(net_slot(NetKind::Fetch, 1, dir.path(), Duration::ZERO));
}

#[test]
fn a_slot_taken_a_moment_ago_tells_whether_the_branches_are_fresh() {
    let dir = tempfile::TempDir::new().unwrap();
    let long = Duration::from_secs(3600);
    let fresh = || just_fetched(1, dir.path(), long);
    assert!(!fresh(), "nobody has fetched");
    assert!(net_slot(NetKind::Fetch, 1, dir.path(), long));
    assert!(!fresh(), "a fetch that is running or has failed");
    note_fetched(1, dir.path());
    assert!(!net_slot(NetKind::Fetch, 1, dir.path(), long));
    assert!(fresh());
    assert!(!just_fetched(1, dir.path(), Duration::ZERO));
    assert!(!just_fetched(2, dir.path(), long));
    assert!(net_slot(NetKind::Fetch, 1, dir.path(), Duration::ZERO));
    assert!(!fresh(), "the next fetch has not succeeded yet");

    let mut pass = new_pass(&org_db("owner").1, dir.path(), "owner");
    pass.repo.id = 1;
    let prior = TEST_NET_INTERVAL.replace(long);
    fetch_into(&gb(), &mut pass, FetchMode::Always);
    assert!(!pass.fetched);
    note_fetched(1, dir.path());
    fetch_into(&gb(), &mut pass, FetchMode::Always);
    TEST_NET_INTERVAL.set(prior);
    assert!(pass.fetched && pass.net_ok);
}

#[test]
fn a_recurring_issue_is_reported_once_until_it_changes() {
    let dir = tempfile::TempDir::new().unwrap();
    let issue = |d: &str| SyncIssue::new(Code::AutocommitFailed, "api").detail(d);
    assert_eq!(fresh_issues(7, dir.path(), vec![issue("boom")]).len(), 1);
    assert!(fresh_issues(7, dir.path(), vec![issue("boom")]).is_empty());
    // a different detail is a new problem
    assert_eq!(fresh_issues(7, dir.path(), vec![issue("other")]).len(), 1);
    // it went away and came back: reported again
    assert!(fresh_issues(7, dir.path(), vec![]).is_empty());
    assert_eq!(fresh_issues(7, dir.path(), vec![issue("other")]).len(), 1);
}

#[test]
fn rule_delivery_retries_history_progress_independently_of_report_deduplication() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = AppDb::new(":memory:".into()).unwrap();
    let repo = db
        .upsert_repository("owner/history", None, None, None, None, None)
        .unwrap();
    let repo = db.get_repository(db.bump_repo_id(repo.id)).unwrap();
    let finish = |reason: Option<&str>, committed| {
        let mut pass = new_pass(&repo, dir.path(), "owner");
        pass.halt = true;
        pass.committed = committed;
        if let Some(reason) = reason {
            report_clock_diags(&mut pass, vec![reason.into()]);
        }
        let mut sync = SharedSync::empty();
        sync.passes.push(pass);
        sync.finish(&db, None)
    };

    let pending = "docs/todo.md: shared edit history pending; checked 200 of 526 commits";
    let first = finish(Some(pending), false);
    assert!(first.retry_rule_delivery);
    assert_eq!(first.issues[0].code, Code::SharedChronologyDeferred);
    let repeated = finish(Some(pending), false);
    assert!(repeated.issues.is_empty());
    assert!(repeated.retry_rule_delivery);
    assert!(finish(None, true).retry_rule_delivery);
    assert!(!finish(Some("docs/todo.md: invalid journal"), false).retry_rule_delivery);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn head_history_lookups_for_plumbing() {
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    write(d, "f.md", "v1\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "one"]);
    let v1 = g(d, &["rev-parse", "HEAD:f.md"]);
    write(d, "f.md", "v2\n");
    g(d, &["commit", "-q", "-am", "two"]);
    let v2 = g(d, &["rev-parse", "HEAD:f.md"]);
    let git = gb();
    // present: HEAD's own copy
    assert_eq!(last_version_sha(&git, d, "HEAD", "f.md"), Some(v2.clone()));
    assert!(blobs_in_history(&git, d, "HEAD", "f.md").contains(&v1));
    assert!(blobs_in_history(&git, d, "HEAD", "f.md").contains(&v2));
    // deleted: the version before the deleting commit
    g(d, &["rm", "-q", "f.md"]);
    g(d, &["commit", "-q", "-m", "gone"]);
    assert_eq!(last_version_sha(&git, d, "HEAD", "f.md"), Some(v2));
    assert!(blobs_in_history(&git, d, "HEAD", "f.md").contains(&v1));
    // a blob this history never held, and a file it never had
    let foreign = "1".repeat(40);
    assert!(!blobs_in_history(&git, d, "HEAD", "f.md").contains(&foreign));
    assert_eq!(last_version_sha(&git, d, "HEAD", "never.md"), None);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_repo_in_the_middle_of_a_merge_or_detached_is_left_alone() {
    let fx = two_installs();
    fx.make_participant();
    let dev_before = fx.remote_rev("dev").unwrap();
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    let head = g(&fx.helper_dir, &["rev-parse", "HEAD"]);
    let merge_head = fx.helper_dir.join(".git/MERGE_HEAD");
    fs::write(&merge_head, format!("{}\n", head)).unwrap();
    let out = fx.sync_helper();
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    assert!(out.committed.is_empty());
    assert_eq!(fx.remote_rev("dev").unwrap(), dev_before);
    assert_eq!(g(&fx.helper_dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(fx.helper_status(), None);

    fs::remove_file(&merge_head).unwrap();
    g(&fx.helper_dir, &["checkout", "-q", "--detach"]);
    let out = fx.sync_helper();
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    assert_eq!(fx.remote_rev("dev").unwrap(), dev_before);

    g(&fx.helper_dir, &["checkout", "-q", "helper-dev"]);
    assert_eq!(fx.sync_helper().committed, vec!["api".to_string()]);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn the_old_autocommit_never_touches_a_repo_the_shared_pass_took_over() {
    let fx = two_installs();
    fx.enable_main();
    // In the middle of a merge the shared pass leaves the repo alone; the
    // ordinary auto-commit would try a partial commit there and fail.
    let head = g(&fx.main_dir, &["rev-parse", "HEAD"]);
    fs::write(fx.main_dir.join(".git/MERGE_HEAD"), format!("{}\n", head)).unwrap();
    write(&fx.main_dir, "docs/server-api/api.md", "# API\n");
    let home = tempfile::TempDir::new().unwrap();
    let res = crate::sync::run_project_sync_in(
        &fx.main_db,
        fx.project_id,
        Some(home.path().to_path_buf()),
    )
    .unwrap();
    assert!(
        !res.errors.iter().any(|i| i.code == Code::AutocommitFailed),
        "{:?}",
        res.errors
    );
    assert!(res.committed.is_empty());
    assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), head);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn non_sync_commits_on_a_non_current_branch_block_plumbing_and_push() {
    let fx = two_installs();
    fx.make_participant();
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    fx.sync_helper(); // creates the local dev with our commit and pushes it
                      // The user commits code on the local `dev`, then goes back to its own branch.
    g(&fx.helper_dir, &["checkout", "-q", "dev"]);
    write(&fx.helper_dir, "src.rs", "fn main() {}\n");
    g(&fx.helper_dir, &["add", "src.rs"]);
    g(&fx.helper_dir, &["commit", "-q", "-m", "my code"]);
    g(&fx.helper_dir, &["checkout", "-q", "helper-dev"]);
    let local_dev = g(&fx.helper_dir, &["rev-parse", "dev"]);
    let remote_dev = fx.remote_rev("dev").unwrap();

    write(
        &fx.helper_dir,
        "docs/todo.md",
        &todo(&["T-500000", "T-500001"]),
    );
    let out = fx.sync_helper();
    assert_eq!(
        fx.remote_rev("dev^").unwrap(),
        remote_dev,
        "only the shared changes were published"
    );
    assert_eq!(
        g(&fx.helper_dir, &["rev-parse", "dev"]),
        local_dev,
        "never plumbed"
    );
    assert_eq!(fx.remote_file("dev", "src.rs"), None);
    assert_eq!(fx.helper_status(), None, "{:?}", out.issues);
    assert!(fx
        .remote_file("dev", "docs/todo.md")
        .unwrap()
        .contains("T-500001"));
    // The own branch still went through.
    assert!(fx
        .remote_file("helper-dev", "docs/todo.md")
        .unwrap()
        .contains("T-500001"));
}

/// T-000248 (D5): a two-parent merge on a NON-current branch is never
/// "our linear commit" — not reset, not plumbed, not pushed — even when
/// it carries the `SDH-Participant:` trailer a sync merge writes. Back on
/// the branch, the next sync converges it normally (local ahead → push).
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_merge_commit_on_a_non_current_branch_is_never_reset() {
    let fx = two_installs();
    fx.make_participant();
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    fx.sync_helper();
    // A user merge on the non-current `dev`, trailer and all.
    g(&fx.helper_dir, &["checkout", "-q", "dev"]);
    write(&fx.helper_dir, "src.rs", "fn main() {}\n");
    g(&fx.helper_dir, &["add", "src.rs"]);
    g(&fx.helper_dir, &["commit", "-q", "-m", "my code"]);
    // A foreign commit lands on origin/dev — by hand, since the helper's
    // plumb above made main's own dev non-fast-forwardable.
    write(&fx.main_dir, "docs/server-api/api.md", "# API\n");
    g(&fx.main_dir, &["add", "docs/server-api/api.md"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "api doc"]);
    g(&fx.main_dir, &["fetch", "-q", "origin"]);
    g(&fx.main_dir, &["merge", "-q", "--no-edit", "origin/dev"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    g(&fx.helper_dir, &["fetch", "-q", "origin"]);
    g(
        &fx.helper_dir,
        &[
            "merge",
            "-q",
            "-m",
            "merge origin/dev\n\nSDH-Participant: helper",
            "origin/dev",
        ],
    );
    g(&fx.helper_dir, &["checkout", "-q", "helper-dev"]);
    let merged = g(&fx.helper_dir, &["rev-parse", "dev"]);
    assert_eq!(
        g(&fx.helper_dir, &["rev-list", "--parents", "-n1", "dev"])
            .split_whitespace()
            .count(),
        3,
        "a real merge commit on dev"
    );
    let remote_dev = fx.remote_rev("dev").unwrap();
    // The judgement refuses the two-parent tip, trailer or not.
    assert_eq!(
        local_tip_if_ours(&gb(), &fx.helper_dir, "dev").unwrap(),
        None
    );

    write(
        &fx.helper_dir,
        "docs/todo.md",
        &todo(&["T-500000", "T-500001"]),
    );
    fx.sync_helper();
    assert_eq!(
        g(&fx.helper_dir, &["rev-parse", "dev"]),
        merged,
        "never reset"
    );
    assert_eq!(
        fx.remote_rev("dev^").unwrap(),
        remote_dev,
        "the private merge was not pushed"
    );
    assert_eq!(fx.remote_file("dev", "src.rs"), None);
    assert_eq!(fx.helper_status(), None);
    assert!(fx
        .remote_file("helper-dev", "docs/todo.md")
        .unwrap()
        .contains("T-500001"));

    // Back on the branch the sync publishes the shared state as a
    // detached commit on the remote tip. The user's merge itself
    // never rides a sync push — only the shared paths do (T-000256).
    g(&fx.helper_dir, &["checkout", "-q", "dev"]);
    fx.sync_helper();
    assert_eq!(fx.helper_status(), None);
    assert!(
        git_sync::is_ancestor(&gb(), &fx.helper_dir, &merged, "dev").unwrap(),
        "private history is preserved"
    );
    assert_eq!(
        fx.remote_file("dev", "src.rs"),
        None,
        "private work in the merge never rides a sync push"
    );
    // Whatever was published sits on a shared-only commit whose parent
    // is the old remote tip — not the user's merge.
    let tip = fx.remote_rev("dev").unwrap();
    assert_ne!(tip, merged);
    if tip != remote_dev {
        assert_eq!(
            fx.remote_rev("dev^").as_deref(),
            Some(remote_dev.as_str()),
            "the published commit builds on the remote tip, not the merge"
        );
    }
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_diverged_branch_holding_only_our_commits_keeps_both_histories() {
    let fx = two_installs();
    fx.make_participant();
    let hook = block_pushes_to(&fx, "refs/heads/dev");
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    fx.sync_helper(); // local dev gets our commit; the push of dev is refused
    assert_eq!(fx.helper_status().as_deref(), Some("push_rejected"));
    fs::remove_file(&hook).unwrap();
    // Meanwhile the owner moves origin/dev.
    write(&fx.main_dir, "docs/server-api/api.md", "# API\n");
    fx.sync_main();
    assert!(fx.remote_file("dev", "docs/server-api/api.md").is_some());
    let old_local = g(&fx.helper_dir, &["rev-parse", "dev"]);
    let old_remote = fx.remote_rev("dev").unwrap();

    let out = fx.sync_helper();
    assert!(git_sync::is_ancestor(&gb(), &fx.origin, &old_local, "dev").unwrap());
    assert!(git_sync::is_ancestor(&gb(), &fx.origin, &old_remote, "dev").unwrap());
    assert!(fx
        .remote_file("dev", "docs/todo.md")
        .unwrap()
        .contains("T-500000"));
    assert!(fx.remote_file("dev", "docs/server-api/api.md").is_some());
    assert_eq!(fx.helper_status(), None, "{:?}", out.issues);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_newer_foreign_version_is_not_clobbered_by_plumbing() {
    let fx = two_installs();
    fx.make_participant();
    let req = "docs/server-requirements/x/REQ-001.md";
    write(&fx.helper_dir, req, "theirs\n");
    fx.sync_helper(); // helper-dev and dev now hold the helper's version
    write(&fx.main_dir, req, "mine\n");
    fx.sync_main();
    assert_eq!(
        fx.remote_file("helper-dev", req).as_deref(),
        Some("theirs\n"),
        "the helper's branch keeps a version this checkout never had"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn managed_root_files_are_committed_on_the_current_branch_only() {
    let fx = two_installs();
    fx.make_participant();
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    fx.sync_helper(); // helper-dev exists on origin now
    fx.sync_main(); // main creates its local copy of helper-dev
    write(&fx.main_dir, ".gitignore", "target\n");
    fx.sync_main();
    assert_eq!(
        fx.remote_file("dev", ".gitignore").as_deref(),
        Some("target\n")
    );
    assert_eq!(fx.remote_file("helper-dev", ".gitignore"), None);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn owner_off_the_dev_branch_still_sees_and_prunes_join_requests() {
    let fx = two_installs();
    fx.enable_main();
    g(&fx.main_dir, &["checkout", "-q", "-b", "feature"]);
    fx.sync_helper(); // pending: the request lands in origin/dev
    fx.sync_main(); // fetch; the owner is on `feature`
    assert!(!fx.main_dir.join(".sdh/requests/helper.json").exists());
    let reqs = list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo).unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].login, "helper");

    let s = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
    assert_eq!(s.structure.participants[0].band_start, 500_000);
    fx.sync_main();
    assert!(fx
        .remote_file("dev", ".sdh/project.json")
        .unwrap()
        .contains("\"helper\""));
    assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);
    assert_eq!(g(&fx.main_dir, &["branch", "--show-current"]), "feature");
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn owner_on_clean_dev_behind_a_published_join_request_can_see_and_approve_it() {
    let fx = two_installs();
    fx.enable_main();
    fx.sync_helper();
    g(&fx.main_dir, &["fetch", "--quiet", "origin"]);
    assert_eq!(g(&fx.main_dir, &["branch", "--show-current"]), "dev");
    assert!(g(
        &fx.main_dir,
        &["status", "--porcelain", "--untracked-files=no"]
    )
    .is_empty());
    let requested_tip = g(&fx.main_dir, &["rev-parse", "origin/dev"]);
    assert_ne!(g(&fx.main_dir, &["rev-parse", "HEAD"]), requested_tip);
    let path = ".sdh/requests/helper.json";
    assert!(!fx.main_dir.join(path).exists());
    assert!(fx.remote_file("dev", path).is_some());
    let requests = || list_join_requests(&fx.main_db, Some(&gb()), fx.main_repo).unwrap();
    let pending = requests();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].login, "helper");
    assert_eq!(pending[0].branch, "helper-dev");

    let approval = approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "helper").unwrap();
    assert!(approval.published, "{:?}", approval.note);
    assert!(fx.remote_file("dev", path).is_none());
    assert!(requests().is_empty());

    g(&fx.main_dir, &["checkout", "--detach", &requested_tip]);
    assert!(fx.main_dir.join(path).exists());
    assert!(requests().is_empty());
}

// ----- project scope and probes ---------------------------------------------------

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn phase_a_only_reaches_the_shared_repos_of_the_synced_project() {
    let fx = two_installs();
    fx.enable_main();
    let other = fx
        .main_db
        .create_project("Other", None, "standard")
        .unwrap();
    let none = run_phase_a(&fx.main_db, Some(&gb()), Some(other.id));
    assert!(none.handled.is_empty());
    let some = run_phase_a(&fx.main_db, Some(&gb()), Some(fx.project_id));
    assert!(some.handled.contains(&fx.main_repo));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_role_less_repo_is_probed_at_most_every_ten_minutes_across_restarts() {
    let fx = two_installs();
    fx.enable_main();
    let mut imp = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
    imp.last_probe_unix = Some(unix_now());
    ss::write_shared_import(&fx.helper_db, fx.helper_repo, &imp).unwrap();
    fx.sync_helper();
    assert_eq!(
        fx.helper_db
            .get_shared_state(fx.helper_repo)
            .unwrap()
            .shared_role,
        None,
        "probed a minute ago: not looked at again"
    );
    assert_eq!(fx.remote_file("dev", ".sdh/requests/helper.json"), None);

    imp.last_probe_unix = Some(unix_now() - 700);
    ss::write_shared_import(&fx.helper_db, fx.helper_repo, &imp).unwrap();
    fx.sync_helper();
    assert_eq!(
        fx.helper_db
            .get_shared_state(fx.helper_repo)
            .unwrap()
            .shared_role
            .as_deref(),
        Some("pending")
    );
    assert!(fx.remote_file("dev", ".sdh/requests/helper.json").is_some());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_manual_probe_ignores_the_ten_minute_throttle() {
    let fx = two_installs();
    fx.enable_main();
    let mut imp = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
    imp.last_probe_unix = Some(unix_now());
    ss::write_shared_import(&fx.helper_db, fx.helper_repo, &imp).unwrap();
    let sync = probe_role_less(&fx.helper_db, Some(&gb()));
    assert!(
        sync.handled.contains(&fx.helper_repo),
        "probed a minute ago, but the user pressed the button"
    );
    assert_eq!(
        fx.helper_db
            .get_shared_state(fx.helper_repo)
            .unwrap()
            .shared_role
            .as_deref(),
        Some("pending")
    );
}

// ----- switching off, review round -------------------------------------------------

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn disable_before_any_sync_just_removes_the_files() {
    let fx = two_installs();
    enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap();
    assert!(fx.main_dir.join(".sdh/project.json").exists());
    let head = g(&fx.main_dir, &["rev-parse", "HEAD"]);
    let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(!res.pushed);
    assert!(!fx.main_dir.join(".sdh").exists());
    assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), head);
    let st = fx.main_db.get_shared_state(fx.main_repo).unwrap();
    assert!(!st.shared_mode && st.shared_role.is_none());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn only_the_owner_can_disable_and_nothing_flips_on_a_refusal() {
    let fx = two_installs();
    fx.make_participant();
    assert!(disable_shared_mode(&fx.helper_db, &gb(), fx.helper_repo).is_err());
    let st = fx.helper_db.get_shared_state(fx.helper_repo).unwrap();
    assert_eq!(st.shared_role.as_deref(), Some("contributor"));
    // the owner without the switch on is refused as well
    fx.main_db.set_shared_mode(fx.main_repo, false).unwrap();
    assert!(disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).is_err());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_refused_push_of_the_removal_is_retried_by_the_next_sync() {
    let fx = two_installs();
    fx.enable_main();
    let hook = block_pushes_to(&fx, "refs/heads/dev");
    let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(!res.pushed, "{:?}", res);
    assert!(
        !fx.main_db
            .get_shared_state(fx.main_repo)
            .unwrap()
            .shared_mode
    );
    assert_eq!(fx.main_status().as_deref(), Some("push_failed"));
    assert_eq!(
        ss::read_shared_import(&fx.main_db, fx.main_repo)
            .disabling
            .as_deref(),
        Some("dev")
    );
    assert!(fx.remote_file("dev", ".sdh/project.json").is_some());

    fs::remove_file(&hook).unwrap();
    fx.sync_main();
    assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
    assert_eq!(fx.main_status(), None);
    assert_eq!(
        ss::read_shared_import(&fx.main_db, fx.main_repo).disabling,
        None
    );
}

// ----- BUG-3: switching sharing off, branch clean-up and its failure paths ----------

/// The helper is a contributor whose own branch `helper-dev` is on the remote
/// and tracks `.sdh/project.json` (the owner plumbed it there), checked out in
/// the helper's tree.
fn helper_branch_with_sdh(fx: &TwoInstalls) {
    fx.make_participant();
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    fx.sync_helper(); // helper-dev and dev get the task
    fx.sync_main(); // the owner plumbs the structure into helper-dev
    fx.sync_helper(); // and the helper fast-forwards onto it
    assert!(fx.remote_file("helper-dev", ".sdh/project.json").is_some());
    assert!(fx.helper_dir.join(".sdh/project.json").exists());
}

/// The owner's switch-off as the remote sees it: `.sdh/` gone from dev only.
fn owner_unshares_dev_only(fx: &TwoInstalls) {
    g(&fx.main_dir, &["rm", "-q", "-r", ".sdh"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "unshare"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
}

fn tracks(dir: &Path, rev: &str) -> bool {
    !g(dir, &["ls-tree", "-r", "--name-only", rev, "--", ".sdh"]).is_empty()
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_failed_cleanup_push_is_retried_until_the_branch_on_origin_is_clean() {
    let fx = two_installs();
    helper_branch_with_sdh(&fx);
    owner_unshares_dev_only(&fx);
    let hook = block_pushes_to(&fx, "refs/heads/helper-dev");

    fx.sync_helper();
    // The role went at once; the clean-up is committed but did not reach origin.
    assert_eq!(shared_role_of(&fx), None);
    assert!(!tracks(&fx.helper_dir, "helper-dev"));
    assert!(!fx.helper_dir.join(".sdh/project.json").exists());
    assert!(fx.remote_file("helper-dev", ".sdh/project.json").is_some());
    assert!(
        ss::read_shared_import(&fx.helper_db, fx.helper_repo)
            .pinned_dev_branch
            .is_some(),
        "the pin stays until the clean-up has reached origin"
    );
    // Still pending on the next sync while the push keeps failing.
    fx.sync_helper();
    assert!(fx.remote_file("helper-dev", ".sdh/project.json").is_some());

    fs::remove_file(&hook).unwrap();
    fx.sync_helper();
    assert_eq!(fx.remote_file("helper-dev", ".sdh/project.json"), None);
    assert_eq!(shared_role_of(&fx), None);
    assert_eq!(
        ss::read_shared_import(&fx.helper_db, fx.helper_repo).pinned_dev_branch,
        None,
        "done: the pin is dropped"
    );
    // And it stays done.
    fx.sync_helper();
    assert_eq!(shared_role_of(&fx), None);
    assert!(!tracks(&fx.helper_dir, "helper-dev"));
}

fn shared_role_of(fx: &TwoInstalls) -> Option<String> {
    fx.helper_db
        .get_shared_state(fx.helper_repo)
        .unwrap()
        .shared_role
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn without_the_pinned_dev_ref_nothing_is_deleted() {
    let fx = two_installs();
    helper_branch_with_sdh(&fx);
    owner_unshares_dev_only(&fx);
    // The helper cannot reach the remote and has no copy of origin/dev: the
    // switch-off is not established, so nothing is taken for stale.
    g(
        &fx.helper_dir,
        &["update-ref", "-d", "refs/remotes/origin/dev"],
    );
    g(
        &fx.helper_dir,
        &["remote", "set-url", "origin", "/nonexistent/sdh-remote.git"],
    );
    fx.sync_helper();
    assert_eq!(shared_role_of(&fx).as_deref(), Some("contributor"));
    assert!(tracks(&fx.helper_dir, "helper-dev"));
    assert!(fx.helper_dir.join(".sdh/project.json").exists());
    assert!(ss::read_shared_import(&fx.helper_db, fx.helper_repo)
        .pinned_dev_branch
        .is_some());
}

/// A commit on top of `parent` with the same tree, made without touching any
/// checkout.
fn foreign_commit_on(dir: &Path, branch_ref: &str, parent: &str) {
    let tree = g(dir, &["rev-parse", &format!("{}^{{tree}}", parent)]);
    let c = g(dir, &["commit-tree", &tree, "-p", parent, "-m", "foreign"]);
    g(dir, &["update-ref", branch_ref, &c]);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_diverged_participant_branch_is_skipped_with_a_note() {
    let fx = two_installs();
    helper_branch_with_sdh(&fx);
    // The owner's local copy of helper-dev holds a commit origin does not have,
    // while the helper pushes another one after the owner's last fetch.
    foreign_commit_on(&fx.main_dir, "refs/heads/helper-dev", "origin/helper-dev");
    write(
        &fx.helper_dir,
        "docs/todo.md",
        &todo(&["T-500000", "T-500001"]),
    );
    fx.sync_helper();
    fx.sync_main(); // dev is up to date; helper-dev is diverged and left alone

    let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(res.pushed, "dev itself went through: {:?}", res);
    let note = res.note.unwrap_or_default();
    assert!(
        note.contains("helper-dev") && note.contains("diverged"),
        "{}",
        note
    );
    assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
    assert!(
        fx.remote_file("helper-dev", ".sdh/project.json").is_some(),
        "the diverged branch is left alone"
    );
    // The foreign commit was not pushed.
    assert!(!g(&fx.origin, &["log", "--format=%s", "helper-dev"])
        .lines()
        .any(|s| s == "foreign"));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_retried_removal_is_made_again_on_top_of_a_branch_origin_moved_past() {
    let fx = two_installs();
    helper_branch_with_sdh(&fx);
    let hook = block_pushes_to(&fx, "refs/heads/helper-dev");
    let res = disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(!res.pushed, "{:?}", res);
    assert_eq!(fx.main_status().as_deref(), Some("push_failed"));
    let imp = ss::read_shared_import(&fx.main_db, fx.main_repo);
    assert_eq!(imp.disabling_branches, vec!["helper-dev".to_string()]);
    // dev already went through; helper-dev still tracks .sdh on origin.
    assert_eq!(fx.remote_file("dev", ".sdh/project.json"), None);
    assert!(fx.remote_file("helper-dev", ".sdh/project.json").is_some());

    // The contributor pushes first: origin's helper-dev moves past the
    // owner's local copy (which holds the removal commit).
    fs::remove_file(&hook).unwrap();
    write(&fx.helper_dir, "extra.txt", "x\n");
    g(&fx.helper_dir, &["add", "extra.txt"]);
    g(&fx.helper_dir, &["commit", "-q", "-m", "extra"]);
    g(&fx.helper_dir, &["push", "-q", "origin", "helper-dev"]);

    fx.sync_main();
    assert_eq!(fx.remote_file("helper-dev", ".sdh/project.json"), None);
    assert_eq!(
        fx.remote_file("helper-dev", "extra.txt").as_deref(),
        Some("x\n"),
        "the contributor's commit is kept"
    );
    assert_eq!(fx.main_status(), None);
    let imp = ss::read_shared_import(&fx.main_db, fx.main_repo);
    assert_eq!(imp.disabling, None);
    assert!(imp.disabling_branches.is_empty());
}

// ----- T-000221: import of what arrived by commit ------------------------------

use crate::models::{ActivityEvent, FileBugNote, TimelineFilter};

fn note(id: &str, desc: &str, status: &str, attempts: i32) -> FileBugNote {
    FileBugNote {
        id: id.to_string(),
        date: "2026-10-01".to_string(),
        description: desc.to_string(),
        severity: "major".to_string(),
        category: "logic".to_string(),
        status: status.to_string(),
        fix_attempts: attempts,
        comment: None,
    }
}

fn bugs_md(notes: &[FileBugNote]) -> String {
    crate::export::generate_bug_reports(notes)
}

fn events(db: &AppDb, author: Option<&str>) -> Vec<ActivityEvent> {
    db.read_timeline_filtered(
        &TimelineFilter {
            start_date: "1970-01-01".into(),
            end_date: "2100-01-01".into(),
            event_kinds: None,
            project_ids: None,
            repo_ids: None,
            search: None,
            author: author.filter(|a| *a != "me").map(String::from),
            author_is_me: author == Some("me"),
        },
        0,
        1000,
    )
    .unwrap()
}

fn bug_events_of(db: &AppDb, display_id: &str) -> Vec<ActivityEvent> {
    events(db, None)
        .into_iter()
        .filter(|e| e.kind == "bug_event" && e.bug_display_id.as_deref() == Some(display_id))
        .collect()
}

fn task_events_of(db: &AppDb, task_id: &str) -> Vec<ActivityEvent> {
    events(db, None)
        .into_iter()
        .filter(|e| e.kind == "task_event" && e.task_display_id.as_deref() == Some(task_id))
        .collect()
}

/// An owner DB bug, with its `created` event, and the MD regenerated.
fn owner_bug(fx: &TwoInstalls, nid: i64, desc: &str, status: &str, attempts: i32) {
    let bug = fx
        .main_db
        .insert_bug(
            fx.main_repo,
            nid,
            "2026-10-01T00:00:00Z",
            desc,
            "major",
            "logic",
            status,
            attempts,
            None,
            (status == "confirmed").then_some("2026-10-02T00:00:00Z"),
        )
        .unwrap();
    fx.main_db
        .insert_bug_event(bug.id, "created", None, Some("created"), &bug.created_at)
        .unwrap();
    for _ in 0..attempts {
        fx.main_db
            .insert_bug_event(
                bug.id,
                "entered_testing",
                Some("in-progress"),
                Some("testing"),
                "2026-10-01T10:00:00Z",
            )
            .unwrap();
    }
}

fn entered_testing(db: &AppDb, display_id: &str) -> usize {
    bug_events_of(db, display_id)
        .iter()
        .filter(|e| e.event_type == "entered_testing")
        .count()
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_bug_the_helper_committed_arrives_with_its_author_and_events() {
    let fx = two_installs();
    fx.make_participant();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    let mut b = note("B-500000", "found by helper", "testing", 2);
    b.comment = Some("see logs".into());
    write(&fx.helper_dir, "docs/bug-reports.md", &bugs_md(&[b]));
    fx.sync_helper();

    fx.sync_main();
    let got = fx
        .main_db
        .get_bug_by_display_id(fx.main_repo, "B-500000")
        .unwrap()
        .expect("the helper's bug is in the owner's database");
    assert_eq!(got.numeric_id, 500000);
    assert_eq!(got.description, "found by helper");
    assert_eq!(got.status, "testing");
    assert_eq!(got.fix_attempts, 2);
    assert_eq!(got.comment.as_deref(), Some("see logs"));
    assert!(got.created_at.starts_with("2026-10-01"));

    let evs = bug_events_of(&fx.main_db, "B-500000");
    assert!(evs.iter().any(|e| e.event_type == "created"));
    assert_eq!(
        entered_testing(&fx.main_db, "B-500000"),
        got.fix_attempts as usize,
        "COUNT(entered_testing) == fix_attempts"
    );
    // No trailer range on the first import: the band owner is the author.
    assert!(evs.iter().all(|e| e.author.as_deref() == Some("helper")));
    // The work tree still holds the row (the reconcile did not drop it).
    assert!(fs::read_to_string(fx.main_dir.join("docs/bug-reports.md"))
        .unwrap()
        .contains("B-500000"));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_committed_protected_change_is_accepted_and_attributed_by_trailer() {
    let fx = two_installs();
    fx.make_participant();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    owner_bug(&fx, 1, "original text", "created", 0);
    crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
    fx.sync_main(); // committed + pushed: its own content, nothing to import
    let imp = ss::read_shared_import(&fx.main_db, fx.main_repo);
    assert!(
        imp.blobs.contains_key("docs/bug-reports.md"),
        "the own commit is recorded: {:?}",
        imp
    );
    fx.sync_helper(); // the helper receives the file

    let text = fs::read_to_string(fx.helper_dir.join("docs/bug-reports.md")).unwrap();
    assert!(text.contains("original text"));
    // The helper's UI changes a protected field and the status; the sync
    // commits the rendering.
    let hb = fx
        .helper_db
        .get_bug_by_display_id(fx.helper_repo, "B-000001")
        .unwrap()
        .expect("migrated from the file that arrived");
    fx.helper_db
        .update_bug_fields(hb.id, Some("helper rewrote it"), None, None, None)
        .unwrap();
    fx.helper_db
        .update_bug_status(hb.id, "in-progress", None, None)
        .unwrap();
    crate::sync::bugs::regenerate_bugs_md(&fx.helper_db, fx.helper_repo).unwrap();
    fx.sync_helper();

    fx.sync_main();
    let got = fx
        .main_db
        .get_bug_by_display_id(fx.main_repo, "B-000001")
        .unwrap()
        .unwrap();
    assert_eq!(got.description, "helper rewrote it");
    assert_eq!(got.status, "in-progress");
    let evs = bug_events_of(&fx.main_db, "B-000001");
    let taken = evs.iter().find(|e| e.event_type == "taken").unwrap();
    // B-000001 lies in main's band, so only the trailer can name the helper.
    assert_eq!(taken.author.as_deref(), Some("helper"));
    let created = evs.iter().find(|e| e.event_type == "created").unwrap();
    assert_eq!(created.author, None);
    // The rendering sticks.
    assert!(fs::read_to_string(fx.main_dir.join("docs/bug-reports.md"))
        .unwrap()
        .contains("helper rewrote it"));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_uncommitted_local_edit_of_a_protected_field_is_restored() {
    let fx = two_installs();
    fx.make_participant();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    owner_bug(&fx, 1, "original text", "created", 0);
    crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
    fx.sync_main();

    let path = fx.main_dir.join("docs/bug-reports.md");
    let edited = fs::read_to_string(&path)
        .unwrap()
        .replace("original text", "local AI changed it");
    fs::write(&path, edited).unwrap();
    fx.sync_main();

    let got = fx
        .main_db
        .get_bug_by_display_id(fx.main_repo, "B-000001")
        .unwrap()
        .unwrap();
    assert_eq!(got.description, "original text");
    assert!(fs::read_to_string(&path).unwrap().contains("original text"));
    assert!(!fs::read_to_string(&path)
        .unwrap()
        .contains("local AI changed it"));
}

/// T-000268: the fleet-deletion convergence for bugs. The helper
/// hard-deletes the bug through the UI path (DB delete + regen) — the only
/// channel that can birth a tombstone, because reconcile has nothing left
/// to restore — the auto-commit stamps it, the owner merges the file
/// without the row, and reconcile reads the tombstone: the DB row follows
/// the deletion instead of being resurrected into an endless ping-pong.
#[ignore = "spawns git: very slow on Windows (7 full sync passes); run with --include-ignored (CI does)"]
#[test]
fn a_fleet_deleted_bug_leaves_every_database_and_stays_dead() {
    let fx = two_installs();
    fx.make_participant_via_syncs();
    for login in ["owner", "helper"] {
        write(
            &fx.main_dir,
            &format!(".sdh/app-versions/{}.json", login),
            "{\"app_version\":\"1.25.0\"}\n",
        );
    }
    g(&fx.main_dir, &["add", ".sdh/app-versions"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "versions"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo).unwrap();
    fx.sync_helper();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    owner_bug(&fx, 1, "doomed row", "created", 0);
    crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
    fx.sync_main();
    fx.sync_helper();

    // The helper holds the row in its own database — the fixture premise.
    let hb = fx
        .helper_db
        .get_bug_by_display_id(fx.helper_repo, "B-000001")
        .unwrap()
        .expect("the helper migrated the arriving row");

    // The UI delete path: DB row gone, the regen drops the line.
    fx.helper_db.delete_bug(hb.id).unwrap();
    crate::sync::bugs::regenerate_bugs_md(&fx.helper_db, fx.helper_repo).unwrap();
    fx.sync_helper();

    // Premise check: the tombstone rode the helper's commit.
    let ledger_text = fs::read_to_string(
        fx.helper_dir
            .join(".sdh/edit-clocks/docs--bug-reports.md.json"),
    )
    .expect("the ledger exists post-activation");
    assert!(
        ledger_text.contains("r:B-000001"),
        "the deletion stamped the row key: {}",
        ledger_text
    );

    // The owner merges: the file arrives without the row, the unioned
    // ledger carries the tombstone — reconcile must delete, not restore.
    fx.sync_main();
    assert!(
        fx.main_db
            .get_bug_by_display_id(fx.main_repo, "B-000001")
            .unwrap()
            .is_none(),
        "the owner DB row follows the fleet deletion"
    );
    assert!(
        !fs::read_to_string(fx.main_dir.join("docs/bug-reports.md"))
            .unwrap()
            .contains("B-000001"),
        "the render must not resurrect the tombstoned row"
    );

    // Convergence: a full round settles whatever the propagation carried,
    // then the fleet must fall silent — no resurrection, no new commits.
    fx.sync_helper();
    fx.sync_main();
    let count = |dir: &Path, rev: &str| -> String { g(dir, &["rev-list", "--count", rev]) };
    let before = count(&fx.main_dir, "dev");
    fx.sync_main();
    fx.sync_helper();
    fx.sync_main();
    assert!(
        fx.main_db
            .get_bug_by_display_id(fx.main_repo, "B-000001")
            .unwrap()
            .is_none(),
        "the row stays dead"
    );
    assert!(
        !fs::read_to_string(fx.helper_dir.join("docs/bug-reports.md"))
            .unwrap()
            .contains("B-000001"),
        "the helper copy stays clean"
    );
    assert_eq!(before, count(&fx.main_dir, "dev"), "converged means silent");
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_row_only_the_work_tree_has_is_not_a_bug() {
    let fx = two_installs();
    fx.make_participant();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    owner_bug(&fx, 1, "real one", "created", 0);
    crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
    fx.sync_main();
    let path = fx.main_dir.join("docs/bug-reports.md");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("- B-000009 | 2026-10-05 | invented by AI | major | logic | created | 0 |\n");
    fs::write(&path, text).unwrap();
    fx.sync_main();
    assert!(fx
        .main_db
        .get_bug_by_display_id(fx.main_repo, "B-000009")
        .unwrap()
        .is_none());
    assert!(!fs::read_to_string(&path).unwrap().contains("B-000009"));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_confirmed_bug_removed_by_commit_is_archived_a_live_one_is_kept() {
    let fx = two_installs();
    fx.make_participant();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    // helper-dev must exist on origin so that the owner plumbs into it.
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    fx.sync_helper();
    fx.sync_main();
    owner_bug(&fx, 1, "verdict given", "confirmed", 1);
    owner_bug(&fx, 2, "still open", "testing", 1);
    crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
    fx.sync_main(); // committed to dev and plumbed into helper-dev
    fx.sync_helper(); // the helper receives the file

    // The helper's local AI deletes both rows. The live one is restored, the
    // confirmed one is acknowledged; the sync commits and plumbs that into
    // origin's dev, which still holds both rows from the owner.
    write(&fx.helper_dir, "docs/bug-reports.md", &bugs_md(&[]));
    fx.sync_helper();
    assert!(!fx
        .remote_file("dev", "docs/bug-reports.md")
        .unwrap()
        .contains("B-000001"));

    fx.sync_main();
    let confirmed = fx
        .main_db
        .get_bug_by_display_id(fx.main_repo, "B-000001")
        .unwrap()
        .unwrap();
    assert!(confirmed.archived_from_md_at.is_some(), "acknowledged");
    let live = fx
        .main_db
        .get_bug_by_display_id(fx.main_repo, "B-000002")
        .unwrap()
        .unwrap();
    assert_eq!(live.status, "testing");
    assert_eq!(live.archived_from_md_at, None);
    let rendered = fs::read_to_string(fx.main_dir.join("docs/bug-reports.md")).unwrap();
    assert!(rendered.contains("B-000002"), "re-rendered:\n{}", rendered);
    assert!(!rendered.contains("B-000001"));
    // The deletion stays deleted on both branches after the next rounds.
    fx.sync_main();
    fx.sync_helper();
    for branch in ["dev", "helper-dev"] {
        let t = fx.remote_file(branch, "docs/bug-reports.md").unwrap();
        assert!(!t.contains("B-000001"), "{} resurrected it:\n{}", branch, t);
        assert!(
            t.contains("B-000002"),
            "{} lost the live bug:\n{}",
            branch,
            t
        );
    }
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn task_events_carry_the_author_of_the_commit_and_local_edits_carry_none() {
    let fx = two_installs();
    fx.make_participant();
    write(&fx.main_dir, "docs/todo.md", &todo(&["T-000001"]));
    crate::sync::tasks::sync_tasks_for_repo(&fx.main_db, fx.main_repo).unwrap();
    fx.sync_main(); // committed
    fx.sync_helper();

    let started = fs::read_to_string(fx.helper_dir.join("docs/todo.md"))
        .unwrap()
        .replace("| open |", "| in-progress |");
    write(&fx.helper_dir, "docs/todo.md", &started);
    fx.sync_helper();

    fx.sync_main(); // arrives
    let evs = task_events_of(&fx.main_db, "T-000001");
    let taken = evs.iter().find(|e| e.event_type == "taken").unwrap();
    assert_eq!(taken.author.as_deref(), Some("helper"));
    let before = evs.len();

    // The ordinary disk run after the import sees nothing new.
    crate::sync::tasks::sync_tasks_for_repo(&fx.main_db, fx.main_repo).unwrap();
    assert_eq!(task_events_of(&fx.main_db, "T-000001").len(), before);

    // A local edit made afterwards is this install's own.
    let reviewed = fs::read_to_string(fx.main_dir.join("docs/todo.md"))
        .unwrap()
        .replace("| in-progress |", "| review |");
    write(&fx.main_dir, "docs/todo.md", &reviewed);
    crate::sync::tasks::sync_tasks_for_repo(&fx.main_db, fx.main_repo).unwrap();
    let evs = task_events_of(&fx.main_db, "T-000001");
    let review = evs.iter().find(|e| e.event_type == "review").unwrap();
    assert_eq!(review.author, None);
    // And the author filter finds exactly the helper's events.
    let mine = events(&fx.main_db, Some("helper"));
    assert!(!mine.is_empty());
    assert!(mine.iter().all(|e| e.author.as_deref() == Some("helper")));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn the_first_sync_is_a_baseline_and_applies_nothing_spurious() {
    let fx = two_installs();
    fx.make_participant();
    // The owner commits a bug and a task.
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    owner_bug(&fx, 1, "shared bug", "testing", 1);
    crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
    write(&fx.main_dir, "docs/todo.md", &todo(&["T-000001"]));
    fx.sync_main();

    // The helper already has the same bug and the same (older) task in its
    // own database, and has never imported anything.
    let hb = fx
        .helper_db
        .insert_bug(
            fx.helper_repo,
            1,
            "2026-10-01T00:00:00Z",
            "shared bug",
            "major",
            "logic",
            "testing",
            1,
            None,
            None,
        )
        .unwrap();
    fx.helper_db
        .insert_bug_event(hb.id, "created", None, Some("created"), &hb.created_at)
        .unwrap();
    fx.helper_db
        .insert_bug_event(
            hb.id,
            "entered_testing",
            Some("in-progress"),
            Some("testing"),
            "2026-10-01T10:00:00Z",
        )
        .unwrap();
    fx.helper_db
        .set_bugs_migrated_at(fx.helper_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    fx.helper_db
        .insert_task(
            fx.helper_repo,
            "T-000001",
            "T",
            "task T-000001",
            Some(1.0),
            Some("low"),
            Some("in-progress"),
            Some("v1.0.0"),
            "todo",
            "2026-10-01",
        )
        .unwrap();
    fx.helper_db
        .mark_tasks_migrated(fx.helper_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    let bugs_before = bug_events_of(&fx.helper_db, "B-000001").len();
    let tasks_before = task_events_of(&fx.helper_db, "T-000001").len();

    fx.sync_helper();
    assert_eq!(bug_events_of(&fx.helper_db, "B-000001").len(), bugs_before);
    assert_eq!(
        fx.helper_db
            .get_bug_by_display_id(fx.helper_repo, "B-000001")
            .unwrap()
            .unwrap()
            .fix_attempts,
        1
    );
    // Tasks: the baseline leaves the mirror to the disk run.
    assert_eq!(
        task_events_of(&fx.helper_db, "T-000001").len(),
        tasks_before
    );
    let imp = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
    assert!(imp.blobs.contains_key("docs/todo.md"), "{:?}", imp);
    assert!(imp.blobs["docs/bug-reports.md"].contains('@'));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_file_that_does_not_change_is_not_imported_twice() {
    let fx = two_installs();
    fx.make_participant();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    write(
        &fx.helper_dir,
        "docs/bug-reports.md",
        &bugs_md(&[note("B-500000", "once", "testing", 1)]),
    );
    fx.sync_helper();
    fx.sync_main();
    let n = bug_events_of(&fx.main_db, "B-500000").len();
    assert!(n >= 2);
    fx.sync_main();
    fx.sync_helper();
    fx.sync_main();
    assert_eq!(bug_events_of(&fx.main_db, "B-500000").len(), n);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn authors_follow_the_trailer_or_the_band() {
    let s = ProjectStructure {
        format: 1,
        project: ss::StructProject {
            name: "Acme".into(),
            project_type: "standard".into(),
        },
        main: ss::StructMain {
            login: "Owner".into(),
            dev_branch: "dev".into(),
        },
        repos: vec![],
        microservices: vec![],
        topology: None,
        former: Vec::new(),
        public_ok: false,
        peers: Vec::new(),
        participants: vec![
            ss::Participant {
                login: "helper".into(),
                branch: "h".into(),
                band_start: 500000,
            },
            ss::Participant {
                login: "other".into(),
                branch: "o".into(),
                band_start: 600000,
            },
        ],
    };
    let a = Authors {
        me: "Owner".into(),
        structure: Some(s),
    };
    // one foreign login
    let r = a.rule(Some(vec!["helper".into(), "Helper".into()]));
    assert_eq!(a.resolve(&r, Some(1)).as_deref(), Some("helper"));
    // this install's own login does not count towards "several"
    let r = a.rule(Some(vec!["Owner".into(), "helper".into(), "owner".into()]));
    assert_eq!(a.resolve(&r, Some(42)).as_deref(), Some("helper"));
    // only this install / nobody
    let r = a.rule(Some(vec!["owner".into()]));
    assert_eq!(a.resolve(&r, Some(500001)), None);
    let r = a.rule(Some(vec![]));
    assert_eq!(a.resolve(&r, Some(500001)), None);
    // several logins: per id band; main's own band is this install
    let r = a.rule(Some(vec!["helper".into(), "other".into()]));
    assert_eq!(a.resolve(&r, Some(500010)).as_deref(), Some("helper"));
    assert_eq!(a.resolve(&r, Some(600010)).as_deref(), Some("other"));
    assert_eq!(a.resolve(&r, Some(42)), None);
    // unusable range: same as several
    let r = a.rule(None);
    assert_eq!(a.resolve(&r, Some(600010)).as_deref(), Some("other"));
    assert_eq!(id_number("T-500001"), Some(500001));
    assert_eq!(id_number("B-000042"), Some(42));
    assert_eq!(id_number("nonsense"), None);
}

// ----- T-000220 review minors -----------------------------------------------

fn commit_on(dir: &Path, branch: &str, msg: &str) -> String {
    let tree = g(dir, &["rev-parse", &format!("{}^{{tree}}", branch)]);
    let new = g(dir, &["commit-tree", &tree, "-p", branch, "-m", msg]);
    g(
        dir,
        &["update-ref", &format!("refs/heads/{}", branch), &new],
    );
    new
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn reset_to_origin_uses_the_judged_tip_and_refuses_a_checked_out_branch() {
    let fx = two_installs();
    let dir = &fx.main_dir;
    g(dir, &["branch", "side"]);
    g(dir, &["push", "-q", "origin", "side"]);
    let judged = g(dir, &["rev-parse", "side"]);
    let origin_side = judged.clone();
    // the branch moves after it was judged
    let moved = commit_on(dir, "side", "moved after the judgement");
    assert!(!reset_to_origin(&gb(), dir, "side", &judged).unwrap());
    assert_eq!(g(dir, &["rev-parse", "side"]), moved, "left alone");
    // the judged tip is the current one: reset, with a backup
    assert!(reset_to_origin(&gb(), dir, "side", &moved).unwrap());
    assert_eq!(g(dir, &["rev-parse", "side"]), origin_side);
    assert_eq!(g(dir, &["rev-parse", "refs/sdh-backup/side"]), moved);
    // a checked-out branch is refused outright
    let tip = g(dir, &["rev-parse", "dev"]);
    assert!(reset_to_origin(&gb(), dir, "dev", &tip).is_err());
    assert_eq!(g(dir, &["rev-parse", "dev"]), tip);
    // the judgement itself reports the sha it judged
    assert_eq!(
        local_tip_if_ours(&gb(), dir, "side").unwrap(),
        Some(origin_side)
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_pending_removal_is_fetched_before_it_is_pushed() {
    let fx = two_installs();
    fx.enable_main();
    let hook = block_pushes_to(&fx, "refs/heads/dev");
    disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert_eq!(fx.main_status().as_deref(), Some("push_failed"));
    fs::remove_file(&hook).unwrap();
    // The remote is unreachable now: the retry fails at the fetch.
    g(
        &fx.main_dir,
        &["remote", "set-url", "origin", "/nonexistent/origin.git"],
    );
    fx.sync_main();
    assert_eq!(fx.main_status().as_deref(), Some("fetch_failed"));
    assert_eq!(
        ss::read_shared_import(&fx.main_db, fx.main_repo)
            .disabling
            .as_deref(),
        Some("dev"),
        "still pending"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn enabling_sharing_again_drops_a_leftover_removal_marker() {
    let fx = two_installs();
    fx.enable_main();
    block_pushes_to(&fx, "refs/heads/dev");
    disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert_eq!(
        ss::read_shared_import(&fx.main_db, fx.main_repo)
            .disabling
            .as_deref(),
        Some("dev")
    );
    enable_shared_mode(&fx.main_db, &gb(), fx.main_repo, false).unwrap();
    assert_eq!(
        ss::read_shared_import(&fx.main_db, fx.main_repo).disabling,
        None
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn last_common_blob_finds_the_shared_version_of_unrelated_lineages() {
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    write(d, "f.md", "A\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "a"]);
    let a = g(d, &["rev-parse", "HEAD:f.md"]);
    write(d, "f.md", "C\n");
    g(d, &["commit", "-q", "-am", "c"]);
    // A second root that never shares a commit with `dev`, only the blob A.
    g(d, &["checkout", "-q", "--orphan", "other"]);
    g(d, &["rm", "-rfq", "."]);
    write(d, "f.md", "X\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "x"]);
    write(d, "f.md", "A\n");
    g(d, &["commit", "-q", "-am", "a again"]);
    write(d, "f.md", "B\n");
    g(d, &["commit", "-q", "-am", "b"]);
    let git = gb();
    assert_eq!(git_sync::merge_base(&git, d, "dev", "other").unwrap(), None);
    assert_eq!(
        last_common_blob(&git, d, "dev", "other", "f.md"),
        Some(a.clone())
    );
    assert_eq!(last_common_blob(&git, d, "other", "dev", "f.md"), Some(a));
    // Content recurs: the other side's tip equals an old version, but the
    // last state both held is the one in between.
    g(d, &["checkout", "-q", "dev"]);
    write(
        d, "r.md", "A
",
    );
    g(d, &["add", "r.md"]);
    g(d, &["commit", "-q", "-m", "r1"]);
    write(
        d, "r.md", "X
",
    );
    g(d, &["commit", "-q", "-am", "r2"]);
    let x = g(d, &["rev-parse", "HEAD:r.md"]);
    write(
        d, "r.md", "Z
",
    );
    g(d, &["commit", "-q", "-am", "r3"]);
    g(d, &["checkout", "-q", "other"]);
    write(
        d, "r.md", "A
",
    );
    g(d, &["add", "r.md"]);
    g(d, &["commit", "-q", "-m", "o1"]);
    write(
        d, "r.md", "X
",
    );
    g(d, &["commit", "-q", "-am", "o2"]);
    write(
        d, "r.md", "A
",
    );
    g(d, &["commit", "-q", "-am", "o3"]);
    assert_eq!(last_common_blob(&git, d, "dev", "other", "r.md"), Some(x));
    // nothing in common, and a file neither has
    write(d, "g.md", "only other\n");
    g(d, &["add", "g.md"]);
    g(d, &["commit", "-q", "-m", "g"]);
    assert_eq!(last_common_blob(&git, d, "dev", "other", "g.md"), None);
    assert_eq!(last_common_blob(&git, d, "dev", "other", "nope.md"), None);
}

/// Commit each version of `docs/todo.md` in turn on `branch`; an `orphan`
/// branch shares no commit with the others, only blobs.
fn commit_lineage(d: &Path, branch: &str, orphan: bool, versions: &[&str]) {
    if orphan {
        g(d, &["checkout", "-q", "--orphan", branch]);
        g(d, &["rm", "-rfq", "--ignore-unmatch", "."]);
    } else {
        g(d, &["checkout", "-q", "-B", branch]);
    }
    for (i, v) in versions.iter().enumerate() {
        if *v == "<binary>" {
            // A version that is not text.
            fs::create_dir_all(d.join("docs")).unwrap();
            fs::write(d.join("docs/todo.md"), [0xffu8, 0xfe, 0x00, 0x80]).unwrap();
        } else {
            write(d, "docs/todo.md", v);
        }
        g(d, &["add", "docs/todo.md"]);
        g(d, &["commit", "-q", "-m", &format!("{} {}", branch, i)]);
    }
}

/// `ours` is HEAD's history (the work tree is its tip), `theirs` the
/// plumbed branch's; returns the todo.md the branch holds afterwards.
fn plumb_lineages(ours: &[&str], theirs: &[&str]) -> String {
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    commit_lineage(d, "other", true, theirs);
    commit_lineage(d, "dev", true, ours);
    let spec = vec!["docs/todo.md".to_string()];
    plumb_into_branch(&gb(), d, "other", &spec, "me", &[], &None, &mut Vec::new()).unwrap();
    g(d, &["show", "other:docs/todo.md"])
}

#[test]
fn a_repeating_history_does_not_resurrect_a_row_we_deleted() {
    // S0 = both rows, K = T-000001 deleted. Our history ends one deletion
    // after the branch's tip: the branch is a prefix of ours, so it simply
    // missed the last deletion.
    let s0 = todo(&["T-000001", "T-000002"]);
    let k = todo(&["T-000002"]);
    let got = plumb_lineages(&[&s0, &k, &s0, &k], &[&s0, &k, &s0]);
    assert!(!got.contains("T-000001"), "resurrected:\n{}", got);
    assert!(got.contains("T-000002"));
}

// ----- T-000265/274: clock-ledger union plumbing -----------------------

fn clock_fixture() -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    write(d, "docs/todo.md", &todo(&["T-000001"]));
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "base"]);
    g(d, &["checkout", "-q", "-b", "other"]);
    write(d, "docs/todo.md", &todo(&["T-000002"]));
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "other"]);
    g(d, &["checkout", "-q", "dev"]);
    dir
}

fn ledger_json(pairs: &[(&str, &str, i64, bool)]) -> String {
    use crate::sync::edit_clocks::{ClockEntry, ClockLedger};
    let mut l = ClockLedger::new("docs/todo.md");
    for (k, h, t, del) in pairs {
        l.entries.insert(
            k.to_string(),
            ClockEntry {
                h: h.to_string(),
                t: *t,
                src: format!("src-{}", t),
                del: *del,
            },
        );
    }
    l.serialize().unwrap()
}

const CLOCK_REL: &str = ".sdh/edit-clocks/docs--todo.md.json";

fn commit_clock(d: &Path, json: &str) {
    write(d, CLOCK_REL, json);
    g(d, &["add", CLOCK_REL]);
    g(d, &["commit", "-q", "-m", "clock"]);
}

fn branch_clock(d: &Path, branch: &str) -> String {
    g(d, &["show", &format!("{}:{}", branch, CLOCK_REL)])
}

fn plumb_clocks(d: &Path) -> Vec<String> {
    let spec = vec![".sdh/edit-clocks".to_string()];
    let mut diags = Vec::new();
    plumb_into_branch(&gb(), d, "other", &spec, "me", &[], &None, &mut diags).unwrap();
    diags
}

#[test]
fn clock_ledgers_union_by_key_maximum_not_by_side() {
    let dir = clock_fixture();
    let d = dir.path();
    // Ours: A@100, B@200. Theirs: B@150 (staler), C@300.
    commit_clock(
        d,
        &ledger_json(&[("r:A", "ha", 100, false), ("r:B", "hb2", 200, false)]),
    );
    g(d, &["checkout", "-q", "other"]);
    commit_clock(
        d,
        &ledger_json(&[("r:B", "hb1", 150, false), ("r:C", "hc", 300, false)]),
    );
    g(d, &["checkout", "-q", "dev"]);
    plumb_clocks(d);
    let merged = branch_clock(d, "other");
    use crate::sync::edit_clocks::ClockLedger;
    let l = ClockLedger::parse(merged.as_bytes(), CLOCK_REL).unwrap();
    assert_eq!(l.entries.len(), 3, "{:?}", l.entries.keys());
    // The NEWER B wins even though it is ours — position never decides.
    assert_eq!(l.entries["r:B"].h, "hb2");
    assert_eq!(l.entries["r:B"].t, 200);
    assert_eq!(l.entries["r:A"].t, 100);
    assert_eq!(l.entries["r:C"].t, 300);
}

#[test]
fn clock_union_is_commutative_across_machines() {
    // The same two ledgers plumbed in the opposite orientation must
    // produce the same bytes — the transport cannot be positional.
    let one = {
        let dir = clock_fixture();
        let d = dir.path();
        commit_clock(
            d,
            &ledger_json(&[("r:A", "ha", 100, false), ("r:B", "hb2", 200, false)]),
        );
        g(d, &["checkout", "-q", "other"]);
        commit_clock(
            d,
            &ledger_json(&[("r:B", "hb1", 150, false), ("r:C", "hc", 300, false)]),
        );
        g(d, &["checkout", "-q", "dev"]);
        plumb_clocks(d);
        branch_clock(d, "other")
    };
    let two = {
        let dir = clock_fixture();
        let d = dir.path();
        commit_clock(
            d,
            &ledger_json(&[("r:B", "hb1", 150, false), ("r:C", "hc", 300, false)]),
        );
        g(d, &["checkout", "-q", "other"]);
        commit_clock(
            d,
            &ledger_json(&[("r:A", "ha", 100, false), ("r:B", "hb2", 200, false)]),
        );
        g(d, &["checkout", "-q", "dev"]);
        plumb_clocks(d);
        branch_clock(d, "other")
    };
    assert_eq!(one, two);
}

#[test]
fn a_branch_side_clock_we_lack_is_not_clobbered() {
    let dir = clock_fixture();
    let d = dir.path();
    // Only the branch holds a ledger; we have none — the union is the
    // branch's own content, so nothing is written.
    g(d, &["checkout", "-q", "other"]);
    commit_clock(d, &ledger_json(&[("r:C", "hc", 300, false)]));
    let before = g(d, &["rev-parse", "other"]);
    g(d, &["checkout", "-q", "dev"]);
    plumb_clocks(d);
    assert_eq!(g(d, &["rev-parse", "other"]), before, "no write expected");
}

#[test]
fn our_clock_publishes_to_a_branch_without_one() {
    let dir = clock_fixture();
    let d = dir.path();
    commit_clock(d, &ledger_json(&[("r:A", "ha", 100, false)]));
    plumb_clocks(d);
    use crate::sync::edit_clocks::ClockLedger;
    let l = ClockLedger::parse(branch_clock(d, "other").as_bytes(), CLOCK_REL).unwrap();
    assert_eq!(l.entries["r:A"].t, 100);
}

#[test]
fn a_corrupt_branch_clock_freezes_the_file() {
    let dir = clock_fixture();
    let d = dir.path();
    commit_clock(d, &ledger_json(&[("r:A", "ha", 100, false)]));
    g(d, &["checkout", "-q", "other"]);
    write(d, CLOCK_REL, "{not json");
    g(d, &["add", CLOCK_REL]);
    g(d, &["commit", "-q", "-m", "corrupt"]);
    let before = g(d, &["rev-parse", "other"]);
    g(d, &["checkout", "-q", "dev"]);
    let diags = plumb_clocks(d);
    assert_eq!(
        g(d, &["rev-parse", "other"]),
        before,
        "corruption must not propagate"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.contains("parse clocks") && d.contains(CLOCK_REL) && d.contains("held")),
        "the freeze explains itself through the diagnostics: {:?}",
        diags
    );
}

#[test]
fn the_planner_holds_content_next_to_an_empty_ledger() {
    let dir = clock_fixture();
    let d = dir.path();
    g(d, &["checkout", "-q", "other"]);
    commit_clock(d, "");
    let before = branch_clock(d, "other");
    let foreign = g(d, &["show", "other:docs/todo.md"]);
    g(d, &["checkout", "-q", "dev"]);
    write(d, "docs/todo.md", &todo(&["T-000001", "T-000003"]));
    write(d, "docs/done.md", "an independent document\n");
    let mut diags = Vec::new();
    plumb_into_branch(
        &gb(),
        d,
        "other",
        &["docs".to_string(), ".sdh/edit-clocks".to_string()],
        "me",
        &[],
        &None,
        &mut diags,
    )
    .unwrap();
    assert_eq!(g(d, &["show", "other:docs/todo.md"]), foreign);
    assert_eq!(branch_clock(d, "other"), before);
    assert!(diags.iter().any(|d| d.contains(CLOCK_REL)), "{diags:?}");
    assert_eq!(
        g(d, &["show", "other:docs/done.md"]).trim(),
        "an independent document"
    );
}

// ----- T-000274: write-side stamping at the auto-commit path -----------

fn stamp_fixture() -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    write(d, "docs/todo.md", &todo(&["T-000001"]));
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "base"]);
    dir
}

#[test]
fn incoming_tasks_use_the_committed_clocks_and_author() {
    assert_import_clocks_from_commit(false);
}

#[test]
fn clock_only_task_import_preserves_the_author() {
    assert_import_clocks_from_commit(true);
}

fn assert_import_clocks_from_commit(clock_only: bool) {
    use crate::sync::clock_stamp::stamp_file_baseline;
    use crate::sync::edit_clocks::{ledger_path, render_protocol, ClockLedger};
    use crate::sync::merge_by_id::SharedFileKind;
    let dir = stamp_fixture();
    let root = dir.path();
    let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
    let id = db
        .insert_local_repository(root.to_str().unwrap(), "incoming", None, None)
        .unwrap()
        .id;
    let done = "## 2026-11-27\n- T-000001 | task T-000001 | v1.0.0\n";
    write(root, DONE_REL, done);
    g(root, &["add", DONE_REL]);
    g(root, &["commit", "-qm", "both rows before activation"]);
    crate::sync::tasks::sync_tasks_for_repo(&db, id).unwrap();
    record_own_commit(&db, &gb(), root, id, None);
    let pre_head = g(root, &["rev-parse", "HEAD"]);
    assert_eq!(db.list_tasks_by_repo(id, "done").unwrap().len(), 1);
    let todo = if clock_only {
        std::fs::read_to_string(root.join(TODO_REL)).unwrap()
    } else {
        todo(&["T-000001"]).replace("| open |", "| in-progress |")
    };
    let ledger = |rel, kind, text, t| {
        let mut l = ClockLedger::new(rel);
        stamp_file_baseline(kind, text, &mut l, t, "fixture");
        l.serialize().unwrap()
    };
    let committed = ledger(TODO_REL, SharedFileKind::Todo, &todo, 500);
    write(root, TODO_REL, &todo);
    write(root, CLOCK_REL, &committed);
    write(
        root,
        &ledger_path(DONE_REL),
        &ledger(DONE_REL, SharedFileKind::Done, done, 300),
    );
    write(
        root,
        PROTOCOL_PATH,
        &render_protocol("2026-11-28T00:00:00Z", "abc"),
    );
    g(root, &["add", "-A"]);
    g(
        root,
        &["commit", "-qm", "reopen\n\nSDH-Participant: helper"],
    );
    record_own_commit(&db, &gb(), root, id, Some(&pre_head));
    assert_eq!(
        stored_pair(&ss::read_shared_import(&db, id), TODO_REL).and_then(|(_, commit)| commit),
        Some(pre_head),
        "Phase B may stage pending edits but cannot mark them imported",
    );
    write(
        root,
        CLOCK_REL,
        &ledger(TODO_REL, SharedFileKind::Todo, &todo, 100),
    );
    // This is a parser/ledger fixture without a published owner origin.
    // Exercise the pinned importer directly, not the production gate.
    let repo = db.get_repository(id).unwrap();
    let head = g(root, &["rev-parse", "HEAD"]);
    let import_pinned = || {
        import_mirror_commit(
            &db,
            &gb(),
            &repo,
            root,
            &head,
            Some(&sample_structure()),
            &IMPORT_FILES,
        )
        .unwrap()
    };
    import_pinned();
    assert_eq!(db.list_tasks_by_repo(id, "todo").unwrap().len(), 1);
    assert!(db.list_tasks_by_repo(id, "done").unwrap().is_empty());
    write(root, CLOCK_REL, &committed);
    import_pinned();
    let events = db
        .read_timeline_filtered(
            &crate::models::TimelineFilter {
                start_date: "1970-01-01".into(),
                end_date: "2100-01-01".into(),
                event_kinds: None,
                project_ids: None,
                repo_ids: Some(vec![id]),
                search: None,
                author: None,
                author_is_me: false,
            },
            0,
            100,
        )
        .unwrap();
    let reopened: Vec<_> = events
        .iter()
        .filter(|e| e.event_type == "reopened")
        .collect();
    assert_eq!(reopened.len(), 1, "{events:?}");
    assert_eq!(reopened[0].author.as_deref(), Some("helper"));
}

fn worktree_clock(d: &Path) -> Option<String> {
    let p = d.join(CLOCK_REL);
    std::fs::read_to_string(p).ok()
}

#[test]
fn stamping_marks_exactly_the_worktree_delta() {
    let dir = stamp_fixture();
    let d = dir.path();
    // Edit one field (status) of the one row in the work tree.
    let edited = todo(&["T-000001"]).replace("| open |", "| review |");
    write(d, "docs/todo.md", &edited);
    stamp_worktree_clocks(&gb(), d);
    let json = worktree_clock(d).expect("ledger written");
    use crate::sync::edit_clocks::{field_key, row_key, ClockLedger};
    let l = ClockLedger::parse(json.as_bytes(), CLOCK_REL).unwrap();
    assert!(l.get(&row_key("T-000001")).is_some(), "row key stamped");
    assert!(
        l.get(&field_key("T-000001", 4)).is_some(),
        "the changed field stamped"
    );
    assert!(
        l.get(&field_key("T-000001", 1)).is_none(),
        "untouched fields must not restamp"
    );
    assert!(l.entries.values().all(|e| e.src.starts_with("w:")));
    assert!(!l.entries.values().any(|e| e.del));
}

#[test]
fn no_worktree_edit_writes_no_ledger() {
    let dir = stamp_fixture();
    let d = dir.path();
    stamp_worktree_clocks(&gb(), d);
    assert!(worktree_clock(d).is_none(), "inert without a delta");
}

#[cfg(windows)]
#[test]
fn failed_atomic_clock_write_holds_both_paths() {
    let dir = stamp_fixture();
    let d = dir.path();
    let original = ledger_json(&[("r:OLD", "keep", 50, false)]);
    commit_clock(d, &original);
    let clock = d.join(CLOCK_REL);
    let mut permissions = std::fs::metadata(&clock).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&clock, permissions.clone()).unwrap();
    write(
        d,
        TODO_REL,
        &todo(&["T-000001"]).replace("| open |", "| review |"),
    );
    let mut diags = Vec::new();
    let result = stamp_worktree(&gb(), d, &[TODO_REL.into(), CLOCK_REL.into()], &mut diags);
    permissions.set_readonly(false);
    std::fs::set_permissions(&clock, permissions).unwrap();
    let held = result.unwrap();
    assert_eq!(held, BTreeSet::from([TODO_REL.into(), CLOCK_REL.into()]));
    assert_eq!(worktree_clock(d).unwrap(), original);
    assert!(diags.iter().any(|d| d.starts_with(CLOCK_REL)), "{diags:?}");
}

#[test]
fn stamping_preserves_the_ledgers_existing_entries() {
    let dir = stamp_fixture();
    let d = dir.path();
    // HEAD carries a ledger with an entry the new diff does not touch.
    write(d, CLOCK_REL, &ledger_json(&[("r:OLD", "hold", 50, false)]));
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "with clock"]);
    let edited = todo(&["T-000001"]).replace("| open |", "| review |");
    write(d, "docs/todo.md", &edited);
    stamp_worktree_clocks(&gb(), d);
    use crate::sync::edit_clocks::ClockLedger;
    let l = ClockLedger::parse(worktree_clock(d).unwrap().as_bytes(), CLOCK_REL).unwrap();
    assert_eq!(l.entries.get("r:OLD").map(|e| e.t), Some(50));
    assert!(l.entries.len() > 1);
}

#[test]
#[ignore = "spawns git: slow on Windows"]
fn req_marker_stays_unstamped_and_out_of_detached_worktree_commits() {
    let tmp = stamp_fixture();
    let root = tmp.path();
    let git = gb();
    let marker = "docs/InOutBox/outbox/peer/REQ-001_x.impl.md";
    let pact = "docs/InOutBox/pact/peer/PACT-001_x.impl.md";
    let scope = vec!["docs/InOutBox".into(), edit_clocks::CLOCKS_DIR.into()];
    g(root, &["branch", "other"]);
    write(root, marker, "");
    write(root, pact, "");
    for staged in [false, true] {
        if staged {
            g(root, &["add", marker]);
        }
        let index = g(root, &["write-tree"]);
        let held = stamp_worktree(&git, root, &scope, &mut Vec::new()).unwrap();
        assert!(held.contains(marker));
        assert!(!held.contains(pact));
        for clock in edit_clocks::ledger_locations(marker) {
            assert!(held.contains(&clock));
            assert!(!root.join(clock).exists());
        }
        plumb_worktree(
            &git,
            root,
            "other",
            &scope,
            "Owner",
            &[],
            &None,
            &held,
            false,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(git_sync::blob_sha_at(&git, root, "other", marker)
            .unwrap()
            .is_none());
        assert!(git_sync::blob_sha_at(&git, root, "other", pact)
            .unwrap()
            .is_some());
        assert_eq!(g(root, &["write-tree"]), index);
        assert!(root.join(marker).is_file());
    }
}

#[test]
fn whole_file_add_edit_delete_stamp_their_artifact_ledger() {
    let dir = stamp_fixture();
    let d = dir.path();
    let spec = vec!["docs/InOutBox".to_string(), "docs/todo.md".to_string()];
    let rel = "docs/InOutBox/outbox/x/REQ-001_test.md";
    let clock_rel = format!(
        "{}/{}",
        crate::sync::edit_clocks::CLOCKS_DIR,
        crate::sync::edit_clocks::ledger_file_name(rel)
    );
    // A brand-new untracked artifact stamps live with its content hash.
    write(d, ".gitattributes", "docs/InOutBox/** text eol=lf\n");
    write(d, rel, "the request body\r\nline two\n");
    let ack = "docs/InOutBox/inbox/x/ANNOUNCE-001_test.md.ack/reader";
    write(d, ack, "");
    stamp_whole_file_clocks(&gb(), d, &spec);
    let json = std::fs::read_to_string(d.join(&clock_rel)).expect("artifact ledger written");
    let l = crate::sync::edit_clocks::ClockLedger::parse(json.as_bytes(), &clock_rel).unwrap();
    use crate::sync::edit_clocks::{value_hash, FILE_KEY};
    let e = l.get(FILE_KEY).expect("file key present");
    assert!(
        !d.join(crate::sync::edit_clocks::CLOCKS_DIR)
            .join(crate::sync::edit_clocks::ledger_file_name(ack))
            .exists(),
        "an acknowledgement is transported, not UTC-stamped"
    );
    assert!(!e.del);
    assert_eq!(e.h, value_hash(b"the request body\nline two\n"));
    let t_add = e.t;
    // A byte-identical pass does not restamp.
    let before = std::fs::read_to_string(d.join(&clock_rel)).unwrap();
    stamp_whole_file_clocks(&gb(), d, &spec);
    assert_eq!(std::fs::read_to_string(d.join(&clock_rel)).unwrap(), before);
    // Commit, then edit: the stamp refreshes with the new hash.
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "add req"]);
    let committed = git_sync::show_file(&gb(), d, "HEAD", rel).unwrap().unwrap();
    assert_eq!(e.h, value_hash(&committed));
    write(d, rel, "the request body v2");
    stamp_whole_file_clocks(&gb(), d, &spec);
    let json = std::fs::read_to_string(d.join(&clock_rel)).unwrap();
    let l = crate::sync::edit_clocks::ClockLedger::parse(json.as_bytes(), &clock_rel).unwrap();
    let e = l.get(FILE_KEY).unwrap();
    assert_eq!(e.h, value_hash("the request body v2".as_bytes()));
    assert!(e.t >= t_add);
    // Commit, then delete: the tombstone lands in the artifact ledger.
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "edit req"]);
    std::fs::remove_file(d.join(rel)).unwrap();
    stamp_whole_file_clocks(&gb(), d, &spec);
    let json = std::fs::read_to_string(d.join(&clock_rel)).unwrap();
    let l = crate::sync::edit_clocks::ClockLedger::parse(json.as_bytes(), &clock_rel).unwrap();
    assert!(l.get(FILE_KEY).unwrap().del, "deletion is a tombstone");
}

#[test]
fn whole_file_stamping_skips_task_files_and_sdh_internals() {
    let dir = stamp_fixture();
    let d = dir.path();
    let spec = vec!["docs/todo.md".to_string(), ".sdh/edit-clocks".to_string()];
    // A dirty task file must not grow a whole-file ledger of its own
    // (it is entity-tracked), and neither must a ledger file itself.
    let edited = todo(&["T-000001"]).replace("| open |", "| review |");
    write(d, "docs/todo.md", &edited);
    write(d, CLOCK_REL, "{\"format\":1}");
    stamp_whole_file_clocks(&gb(), d, &spec);
    let task_clock = format!(
        "{}/{}",
        crate::sync::edit_clocks::CLOCKS_DIR,
        crate::sync::edit_clocks::ledger_file_name("docs/todo.md")
    );
    // docs/todo.md's ledger exists only as the entity ledger we just
    // wrote manually — the whole-file pass must not have touched it.
    assert_eq!(
        std::fs::read_to_string(d.join(&task_clock)).unwrap(),
        "{\"format\":1}"
    );
    let inner_clock = format!(
        "{}/{}",
        crate::sync::edit_clocks::CLOCKS_DIR,
        crate::sync::edit_clocks::ledger_file_name(CLOCK_REL)
    );
    assert!(
        !d.join(&inner_clock).exists(),
        "a ledger never gets a ledger of its own"
    );
}

#[test]
fn a_corrupt_worktree_ledger_freezes_stamping() {
    let dir = stamp_fixture();
    let d = dir.path();
    write(d, CLOCK_REL, "{corrupt");
    let edited = todo(&["T-000001"]).replace("| open |", "| review |");
    write(d, "docs/todo.md", &edited);
    stamp_worktree_clocks(&gb(), d);
    assert_eq!(
        worktree_clock(d).as_deref(),
        Some("{corrupt"),
        "corruption is frozen, never silently rewritten"
    );
}

// ----- T-000267/D1a: clocked resolution in the plumbing planner --------

/// Both sides edited the same row's status away from the base's `open`:
/// dev carries `review` (stamped at `t_ours`), other carries `done`
/// (stamped at `t_theirs`), each side's ledger committed on its branch.
/// `with_protocol` commits `.sdh/protocol.json` on dev. Returns the todo
/// the plumbing writes onto `other`.
fn clocked_plumb(t_ours: i64, t_theirs: i64, with_protocol: bool) -> String {
    use crate::sync::clock_stamp::stamp_file_delta;
    use crate::sync::edit_clocks::{render_protocol, ClockLedger};
    use crate::sync::merge_by_id::SharedFileKind;
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    let base = todo(&["T-000001"]);
    write(d, "docs/todo.md", &base);
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "base"]);
    g(d, &["checkout", "-q", "-b", "other"]);
    // Their side: status done, ledger stamped at t_theirs.
    let theirs = base.replace("| open |", "| done |");
    write(d, "docs/todo.md", &theirs);
    let mut lth = ClockLedger::new("docs/todo.md");
    stamp_file_delta(
        SharedFileKind::Todo,
        &base,
        &theirs,
        &mut lth,
        t_theirs,
        "src-theirs",
    );
    write(d, CLOCK_REL, &lth.serialize().unwrap());
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "theirs done"]);
    g(d, &["checkout", "-q", "dev"]);
    // Our side: status review, ledger stamped at t_ours.
    let ours = base.replace("| open |", "| review |");
    write(d, "docs/todo.md", &ours);
    let mut lou = ClockLedger::new("docs/todo.md");
    stamp_file_delta(
        SharedFileKind::Todo,
        &base,
        &ours,
        &mut lou,
        t_ours,
        "src-ours",
    );
    write(d, CLOCK_REL, &lou.serialize().unwrap());
    if with_protocol {
        write(
            d,
            ".sdh/protocol.json",
            &render_protocol("2026-11-27T00:00:00Z", "abc"),
        );
    }
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "ours review"]);
    let spec = vec!["docs/todo.md".to_string(), ".sdh/edit-clocks".to_string()];
    plumb_into_branch(&gb(), d, "other", &spec, "me", &[], &None, &mut Vec::new()).unwrap();
    g(d, &["show", "other:docs/todo.md"])
}

#[test]
fn post_activation_the_later_utc_stamp_wins_regardless_of_side() {
    // Their edit is LATER (200 > 100): theirs wins although the merge
    // runs on dev — positional resolution would have kept ours.
    let got = clocked_plumb(100, 200, true);
    assert!(
        got.contains("| done |"),
        "theirs must win:
{}",
        got
    );
    assert!(!got.contains("| review |"));
    // And the mirror: our edit later — ours wins.
    let got = clocked_plumb(300, 200, true);
    assert!(
        got.contains("| review |"),
        "ours must win:
{}",
        got
    );
}

#[test]
fn pre_activation_resolution_stays_positional() {
    // Identical fixture without the protocol file: ours wins positionally
    // even though their stamp is later — the gate is real.
    let got = clocked_plumb(100, 200, false);
    assert!(
        got.contains("| review |"),
        "positional ours:
{}",
        got
    );
}

// ----- T-000273: file-level clocked resolution -------------------------

const REQ_REL: &str = "docs/InOutBox/outbox/x/REQ-001_t.md";

#[test]
fn returning_participant_cannot_publish_a_future_tombstone() {
    use crate::sync::edit_clocks::render_protocol;
    // The participant's fork is not a recipient until reconnect. Neither
    // side's version of the artifact should replace the other on return.
    let dir = stamp_fixture();
    let d = dir.path();
    write(d, REQ_REL, "request\n");
    let path = req_clock_rel();
    let t = unix_now();
    write(d, &path, &file_ledger(t - 120, "owner", Some("request\n")));
    write(
        d,
        PROTOCOL_PATH,
        &render_protocol("2026-11-27T00:00:00Z", "abc"),
    );
    g(d, &["add", "-A"]);
    g(d, &["commit", "-qm", "active fleet"]);
    g(d, &["checkout", "-qb", "offline"]);
    std::fs::remove_file(d.join(REQ_REL)).unwrap();
    let future = file_ledger(t + 48 * 3600, "wrong-clock", None);
    write(d, &path, &future);
    g(d, &["add", "-A"]);
    g(d, &["commit", "-qm", "offline deletion"]);
    let offline = g(d, &["rev-parse", "HEAD"]);
    g(d, &["checkout", "-q", "dev"]);
    write(d, REQ_REL, "owner updated request\n");
    write(
        d,
        &path,
        &file_ledger(t - 20, "owner", Some("owner updated request\n")),
    );
    g(d, &["add", "-A"]);
    g(d, &["commit", "-qm", "edit while participant offline"]);
    let spec = vec![REQ_REL.to_string(), path.clone()];
    let mut diags = Vec::new();
    let out = |diags: &mut Vec<String>| {
        plumb_into_branch(&gb(), d, "offline", &spec, "owner", &[], &None, diags).unwrap()
    };
    assert_eq!(out(&mut diags), BranchCommit::NothingToCommit);
    assert_eq!(g(d, &["rev-parse", "offline"]), offline);
    assert!(
        diags
            .iter()
            .any(|e| e.contains(&path) && e.contains("freezes file")),
        "{diags:?}"
    );
    // The stopped participant repairs the authoritative future register
    // before rejoining; the recorded deletion was later than the edit.
    g(d, &["checkout", "-q", "offline"]);
    let repaired = file_ledger(t - 10, "corrected", None);
    write(d, &path, &repaired);
    g(d, &["add", "-A"]);
    g(d, &["commit", "-qm", "repair clock on affected tip"]);
    g(d, &["checkout", "-q", "dev"]);
    diags.clear();
    assert_eq!(out(&mut diags), BranchCommit::NothingToCommit);
    assert!(diags.iter().all(|e| !e.contains("far-future")), "{diags:?}");
    assert_eq!(g(d, &["show", &format!("offline:{path}")]), repaired);
}

#[test]
fn colliding_legacy_registers_wait_for_the_clock_path_gate() {
    use crate::sync::clock_stamp::stamp_whole_file_change;
    use crate::sync::edit_clocks::{
        encoded_ledger_path, ledger_path, render_protocol, ClockLedger, FILE_KEY,
    };
    let dir = stamp_fixture();
    let root = dir.path();
    let deleted = "docs/InOutBox/outbox/x/REQ-009.md";
    let live = "docs/InOutBox/outbox/x--REQ-009.md";
    let legacy = ledger_path(deleted);
    assert_eq!(legacy, ledger_path(live));
    let dead_path = encoded_ledger_path(deleted).unwrap();
    let live_path = encoded_ledger_path(live).unwrap();
    assert_ne!(dead_path, live_path);
    assert!(encoded_ledger_path(TODO_REL).is_none());
    write(
        root,
        PROTOCOL_PATH,
        &render_protocol("2026-11-28T00:00:00Z", "abc"),
    );
    g(root, &["add", PROTOCOL_PATH]);
    g(root, &["commit", "-qm", "active"]);
    let register = |rel, before, after| {
        let mut ledger = ClockLedger::new(rel);
        stamp_whole_file_change(before, after, &mut ledger, 150, rel);
        ledger.serialize().unwrap()
    };
    g(root, &["checkout", "-qb", "old"]);
    let dead_bytes = register(deleted, Some(b"obsolete\n"), None);
    write(root, &legacy, &dead_bytes);
    g(root, &["add", &legacy]);
    g(
        root,
        &["commit", "-qm", "old writer deleted the nested artifact"],
    );
    g(root, &["checkout", "-q", "dev"]);
    let live_bytes = register(live, None, Some(b"independent\n"));
    write(root, &legacy, &live_bytes);
    write(root, live, "independent\n");
    g(root, &["add", &legacy, live]);
    g(
        root,
        &["commit", "-qm", "another old writer used the same slot"],
    );
    let spec = vec![
        "docs/InOutBox".to_owned(),
        crate::sync::edit_clocks::CLOCKS_DIR.to_owned(),
    ];
    let mut diags = Vec::new();
    let plan = |target, migrate, diags: &mut Vec<String>| {
        shared_commit_on_tip_with_layout(
            &gb(),
            root,
            "dev",
            target,
            "owner",
            &spec,
            &[],
            &None,
            migrate,
            diags,
            None,
            false,
        )
        .unwrap()
    };
    assert!(plan("old", false, &mut diags).is_none(), "{diags:?}");
    assert!(
        diags
            .iter()
            .any(|d| d.contains(deleted) && d.contains(live)),
        "{diags:?}"
    );
    diags.clear();
    let upgraded = plan("old", true, &mut diags).expect("compatible writers can migrate");
    assert!(diags.is_empty(), "{diags:?}");
    let stored = |rel| g(root, &["show", &format!("{upgraded}:{rel}")]);
    let dead = ClockLedger::parse_at(stored(&dead_path).as_bytes(), &dead_path).unwrap();
    let new = ClockLedger::parse_at(stored(&live_path).as_bytes(), &live_path).unwrap();
    assert_eq!(dead.file, deleted);
    assert!(dead.tombstone(FILE_KEY, unix_now()).is_some());
    assert_eq!(new.file, live);
    assert!(new
        .live_stamp(FILE_KEY, b"independent\n", unix_now())
        .is_some());
    assert_eq!(stored(&legacy), dead_bytes);
    assert!(plan(&upgraded, true, &mut diags).is_none(), "{diags:?}");
}

fn req_clock_rel() -> String {
    format!(
        "{}/{}",
        crate::sync::edit_clocks::CLOCKS_DIR,
        crate::sync::edit_clocks::ledger_file_name(REQ_REL)
    )
}

fn file_ledger(t: i64, src: &str, content: Option<&str>) -> String {
    use crate::sync::edit_clocks::{ClockEntry, ClockLedger, FILE_KEY};
    let mut l = ClockLedger::new(REQ_REL);
    l.entries.insert(
        FILE_KEY.to_string(),
        ClockEntry {
            h: content
                .map(|c| crate::sync::edit_clocks::value_hash(c.as_bytes()))
                .unwrap_or_default(),
            t,
            src: src.to_string(),
            del: content.is_none(),
        },
    );
    l.serialize().unwrap()
}

/// Two-branch fixture for file-level resolution: dev is checked out,
/// `other` is the plumbing target. Setup closure receives the repo dir
/// and the branch names so each test arranges the artifact and the
/// ledgers; returns the plumbing target branch's post-plumb state of
/// the artifact plus the diagnostics.
fn clocked_file_plumb(with_protocol: bool, setup: impl Fn(&Path)) -> (bool, Vec<String>) {
    use crate::sync::edit_clocks::render_protocol;
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    write(d, "README.md", "x\n");
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "base"]);
    g(d, &["checkout", "-q", "-b", "other"]);
    g(d, &["checkout", "-q", "dev"]);
    setup(d);
    if with_protocol {
        write(
            d,
            ".sdh/protocol.json",
            &render_protocol("2026-11-27T00:00:00Z", "abc"),
        );
    }
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "setup"]);
    // Everything the setup wrote lands on dev; the `other` branch is
    // arranged by the setup through explicit branch commits.
    let spec = vec!["docs/InOutBox".to_string(), ".sdh/edit-clocks".to_string()];
    let mut diags = Vec::new();
    plumb_into_branch(&gb(), d, "other", &spec, "me", &[], &None, &mut diags).unwrap();
    let present = git_sync::blob_sha_at(&gb(), d, "other", REQ_REL)
        .unwrap()
        .is_some();
    (present, diags)
}

/// Commit files onto `other` without checking it out: stage in a temp
/// index via the work tree is fragile, so the helper writes through a
/// plumbing commit arranged on the branch directly.
fn arrange_other(d: &Path, artifact: Option<&str>, ledger: Option<&str>) {
    // Commit the arranged state on top of `other` through a linked work
    // tree OUTSIDE the repo — an inside one would be swept into dev's
    // own `git add -A` before it is removed.
    let outside = tempfile::TempDir::new().unwrap();
    let wt = outside.path().join("arrange");
    g(d, &["worktree", "add", "-q", wt.to_str().unwrap(), "other"]);
    let aw = std::path::PathBuf::from(&wt);
    if let Some(c) = artifact {
        write(&aw, REQ_REL, c);
    } else {
        let _ = std::fs::remove_file(aw.join(REQ_REL));
    }
    let clock_rel = req_clock_rel();
    if let Some(l) = ledger {
        write(&aw, &clock_rel, l);
    }
    g(&aw, &["add", "-A"]);
    // `--allow-empty`: arranging neither artifact nor ledger means the
    // branch simply stays — the state is what matters, not the commit.
    g(
        &aw,
        &["commit", "-q", "--allow-empty", "-m", "arrange other"],
    );
    g(d, &["worktree", "remove", "--force", wt.to_str().unwrap()]);
    drop(outside);
}

#[test]
fn a_tombstone_suppresses_the_stale_copy_publish() {
    // The REQ-018 kill: dev's work tree holds a stale copy (live t=100),
    // the fleet tombstone is newer (t=300, riding the target branch's
    // ledger). Plumbing must NOT publish — and must say why.
    let dir_setup = |d: &Path| {
        write(d, REQ_REL, "the request body");
        write(
            d,
            &req_clock_rel(),
            &file_ledger(100, "src-ours", Some("the request body")),
        );
        arrange_other(d, None, Some(&file_ledger(300, "src-fleet", None)));
    };
    let (present, diags) = clocked_file_plumb(true, dir_setup);
    assert!(!present, "the stale copy must not publish into the branch");
    assert!(
        diags.iter().any(|d| d.contains("held back")),
        "the suppression explains itself: {:?}",
        diags
    );
}

#[test]
fn a_tombstone_deletes_the_branch_copy() {
    // dev deleted the file fleet-wide; the participant branch still
    // holds it. The clock verdict propagates the deletion — the channel
    // whose absence kept REQ-065 littered in the participant branch.
    let dir_setup = |d: &Path| {
        // dev: no artifact, tombstone ledger.
        write(d, &req_clock_rel(), &file_ledger(300, "src-fleet", None));
        arrange_other(
            d,
            Some("the request body"),
            Some(&file_ledger(100, "src-ours", Some("the request body"))),
        );
    };
    let (present, _diags) = clocked_file_plumb(true, dir_setup);
    assert!(!present, "the deletion must propagate into the branch");
}

#[test]
fn a_simple_add_still_publishes() {
    // No clock evidence at all: the positional publish stands.
    let dir_setup = |d: &Path| {
        write(d, REQ_REL, "the request body");
    };
    let (present, _diags) = clocked_file_plumb(false, dir_setup);
    assert!(present, "a simple add publishes as before");
}

#[test]
fn an_unstamped_add_after_activation_is_held() {
    let (present, diags) = clocked_file_plumb(true, |d| {
        write(d, REQ_REL, "the request body");
    });
    assert!(!present);
    assert!(diags.iter().any(|d| d.contains("missing edit clocks")));
}

#[test]
fn a_legitimate_readd_publishes_over_the_tombstone() {
    // Live t=400 beats tombstone t=300: the re-add is the fleet winner
    // and dev holds its content — it publishes.
    let dir_setup = |d: &Path| {
        write(d, REQ_REL, "the re-added body");
        write(
            d,
            &req_clock_rel(),
            &file_ledger(400, "src-readd", Some("the re-added body")),
        );
        arrange_other(d, None, Some(&file_ledger(300, "src-fleet", None)));
    };
    let (present, _diags) = clocked_file_plumb(true, dir_setup);
    assert!(present, "the winning re-add must publish");
}

#[test]
fn a_superseded_copy_does_not_publish_even_without_a_tombstone() {
    // The fleet winner is content X (t=400) living on a third machine;
    // dev's copy is the older different content C. Not a deletion —
    // simply superseded: no publish, a diag explains.
    let dir_setup = |d: &Path| {
        write(d, REQ_REL, "older content");
        write(
            d,
            &req_clock_rel(),
            &file_ledger(400, "src-fleet", Some("the fleet content")),
        );
        arrange_other(d, None, None);
    };
    let (present, diags) = clocked_file_plumb(true, dir_setup);
    assert!(!present, "the superseded copy must not publish");
    assert!(
        diags.iter().any(|d| d.contains("superseded")),
        "explained: {:?}",
        diags
    );
}

#[test]
fn pre_activation_the_stale_copy_publishes_positionally() {
    // The fixture's honesty control: identical to the ping-pong kill
    // but without the protocol — the positional machinery publishes,
    // reproducing the oscillation the archaeology documented.
    let dir_setup = |d: &Path| {
        write(d, REQ_REL, "the request body");
        write(
            d,
            &req_clock_rel(),
            &file_ledger(100, "src-ours", Some("the request body")),
        );
        arrange_other(d, None, Some(&file_ledger(300, "src-fleet", None)));
    };
    let (present, _diags) = clocked_file_plumb(false, dir_setup);
    assert!(
        present,
        "pre-activation the positional publish reproduces the ping-pong"
    );
}

#[test]
fn file_winner_classification() {
    use crate::sync::edit_clocks::{value_hash, ClockEntry};
    let live = ClockEntry {
        h: value_hash(b"X"),
        t: 100,
        src: "s".to_string(),
        del: false,
    };
    assert!(matches!(
        file_winner(&live, Some(b"X"), Some(b"Y")),
        FileWinner::OursHolds
    ));
    assert!(matches!(
        file_winner(&live, Some(b"Y"), Some(b"X")),
        FileWinner::TheirsHolds
    ));
    assert!(matches!(
        file_winner(&live, Some(b"Y"), Some(b"Z")),
        FileWinner::NeitherHolds
    ));
    let tomb = ClockEntry {
        h: String::new(),
        t: 200,
        src: "s".to_string(),
        del: true,
    };
    assert!(matches!(
        file_winner(&tomb, Some(b"X"), None),
        FileWinner::Tombstone
    ));
}

// ----- T-000267: the merge driver's clocked twin ------------------------

/// The driver's post-activation merge reads both sides' ledgers from the
/// REFS (HEAD and the merging rev), never from the work tree — prove the
/// union reaches the resolution: their later stamp wins although the
/// work tree is ours.
#[test]
fn version_gte_compares_numeric_triples() {
    assert!(version_gte("1.25.0", "1.25.0"));
    assert!(version_gte("1.26.3", "1.25.0"));
    assert!(version_gte("2.0.0", "1.25.0"));
    assert!(!version_gte("1.24.6", "1.25.0"));
    assert!(!version_gte("0.99.99", "1.25.0"));
    assert!(!version_gte("garbage", "1.25.0"));
    assert!(!version_gte("1.25.0", "garbage"));
    assert!(!version_gte("1.25.1.extra", "1.25.1"));
}

#[test]
fn overlapping_req_edits_use_the_clock_winner_in_a_real_merge() {
    assert_req_merge_uses_clock(false);
}

#[test]
fn a_req_rename_does_not_inherit_the_losing_edit() {
    assert_req_merge_uses_clock(true);
}

fn assert_req_merge_uses_clock(rename: bool) {
    use crate::sync::edit_clocks::{
        ledger_path, render_protocol, value_hash, ClockEntry, ClockLedger, FILE_KEY,
    };
    let dir = stamp_fixture();
    let root = dir.path();
    let git = gb();
    register_merge_driver(&git, root).unwrap();
    crate::sync::shared_e2e_tests::arm_driver(root);
    let path = "docs/backend-requirements/REQ-009.md";
    let new_path = "docs/backend-requirements/REQ-010.md";
    let clock = ledger_path(path);
    let original = "# REQ-009\n\nbase value\n";
    let winner = if rename {
        original
    } else {
        "# REQ-009\n\nlater value\n"
    };
    let mut ledger = ClockLedger::new(path);
    ledger.stamp(
        FILE_KEY,
        ClockEntry {
            h: value_hash(original.as_bytes()),
            t: 100,
            src: "base".into(),
            del: false,
        },
    );
    write(root, &clock, &ledger.serialize().unwrap());
    write(root, path, original);
    write(
        root,
        PROTOCOL_PATH,
        &render_protocol("2026-11-28T00:00:00Z", "abc"),
    );
    write(
        root,
        ".gitattributes",
        ".sdh/edit-clocks/** merge=sdhclocks\n",
    );
    g(
        root,
        &["add", &clock, PROTOCOL_PATH, path, ".gitattributes"],
    );
    g(root, &["commit", "-qm", "baseline"]);
    g(root, &["checkout", "-qb", "peer"]);
    if rename {
        g(root, &["mv", path, new_path]);
        ledger.stamp(
            FILE_KEY,
            ClockEntry {
                h: String::new(),
                t: 300,
                src: "later".into(),
                del: true,
            },
        );
        write(root, &clock, &ledger.serialize().unwrap());
        let mut moved = ClockLedger::new(new_path);
        moved.stamp(
            FILE_KEY,
            ClockEntry {
                h: value_hash(winner.as_bytes()),
                t: 300,
                src: "later".into(),
                del: false,
            },
        );
        let moved_clock = ledger_path(new_path);
        write(root, &moved_clock, &moved.serialize().unwrap());
        g(root, &["add", &moved_clock]);
    } else {
        write(root, path, winner);
        ledger.stamp(
            FILE_KEY,
            ClockEntry {
                h: value_hash(winner.as_bytes()),
                t: 300,
                src: "later".into(),
                del: false,
            },
        );
        write(root, &clock, &ledger.serialize().unwrap());
    }
    g(root, &["commit", "-qam", "later edit"]);
    g(root, &["checkout", "-q", "dev"]);
    let other = "# REQ-009\n\nother value\n";
    write(root, path, other);
    let mut earlier = ClockLedger::new(path);
    earlier.stamp(
        FILE_KEY,
        ClockEntry {
            h: value_hash(other.as_bytes()),
            t: 200,
            src: "earlier".into(),
            del: false,
        },
    );
    write(root, &clock, &earlier.serialize().unwrap());
    g(root, &["commit", "-qam", "earlier edit"]);
    let local = g(root, &["rev-parse", "HEAD"]);
    let remote = g(root, &["rev-parse", "peer"]);
    let base = git_sync::merge_base(&git, root, &local, &remote).unwrap();
    let plan = shortcuts::plan(
        &git,
        root,
        &local,
        &remote,
        base.as_deref(),
        &[
            "docs/backend-requirements/".into(),
            ".sdh/edit-clocks/".into(),
        ],
    )
    .unwrap();
    assert!(plan.whole_file_resolutions.contains(path));
    let result = merge_checked(
        &git,
        root,
        "dev",
        &local,
        "peer",
        &remote,
        "merge peer",
        &plan.corrections,
        &plan.whole_file_resolutions,
    )
    .unwrap();
    assert!(matches!(result, MergeAttempt::Merged), "{result:?}");
    assert_eq!(
        std::fs::read_to_string(root.join(if rename { new_path } else { path }))
            .unwrap()
            .replace("\r\n", "\n"),
        winner
    );
    if rename {
        assert!(!root.join(path).exists());
    }
}

#[test]
fn current_transport_merge_remains_publishable() {
    use crate::sync::edit_clocks::{ledger_path, render_protocol, ClockLedger};
    let dir = stamp_fixture();
    let root = dir.path();
    let baseline = g(root, &["rev-parse", "HEAD"]);
    let local_path = "docs/backend-requirements/REQ-001.md";
    let incoming_path = "docs/backend-requirements/REQ-002.md";
    let pair = |path: &str, bytes: &[u8]| {
        let mut ledger = ClockLedger::new(path);
        crate::sync::clock_stamp::stamp_whole_file_change(
            None,
            Some(bytes),
            &mut ledger,
            100,
            "fixture",
        );
        [
            FileChange {
                rel_path: path.into(),
                content: Some(FileContent::Bytes(bytes.to_vec())),
            },
            FileChange {
                rel_path: ledger_path(path).into(),
                content: Some(FileContent::Bytes(ledger.serialize().unwrap().into_bytes())),
            },
        ]
    };
    write(
        root,
        PROTOCOL_PATH,
        &render_protocol("2026-11-28T00:00:00Z", &baseline),
    );
    g(root, &["add", PROTOCOL_PATH]);
    g(root, &["commit", "-qm", "protocol for transport fixture"]);
    g(root, &["checkout", "-qb", "peer"]);
    for file in pair(incoming_path, b"incoming\n") {
        let Some(FileContent::Bytes(bytes)) = file.content else {
            unreachable!()
        };
        write(
            root,
            file.rel_path.to_str().unwrap(),
            std::str::from_utf8(&bytes).unwrap(),
        );
    }
    g(root, &["add", "docs/backend-requirements", ".sdh"]);
    g(root, &["commit", "-qm", "incoming"]);
    let remote = g(root, &["rev-parse", "HEAD"]);
    g(root, &["checkout", "-q", "dev"]);
    let git = gb();
    let parent = g(root, &["rev-parse", "HEAD"]);
    let (subject, body) = commit_message("owner");
    let local = git_sync::commit_files_onto_rev(
        &git,
        root,
        &parent,
        &pair(local_path, b"local transport\n"),
        &format!("{subject}\n\n{body}"),
        SDH_COMMIT_NAME,
        SDH_COMMIT_EMAIL,
    )
    .unwrap()
    .unwrap();
    assert!(git_sync::transport::install_current(&git, root, "dev", &parent, &local).unwrap());
    assert!(matches!(
        ff_current(
            &git,
            root,
            "refs/heads/peer",
            &shared_pathspec(Role::Main, "owner", true),
            Role::Main,
            "owner",
            "dev",
            true,
            false,
            None,
        )
        .unwrap(),
        FfResult::Merged
    ));
    let merged = g(root, &["rev-parse", "HEAD"]);
    assert!(commits_are_ours(&git, root, &merged, Some(&remote), true, true).unwrap());
    assert_eq!(g(root, &["rev-parse", "HEAD^2"]), remote);
    assert!(matches!(
        classify_local_commits(&git, root, &merged, Some(&remote), true, true, true).unwrap(),
        LocalCommits::Owned
    ));
}

#[test]
fn deleted_shared_head_is_pruned_and_a_stale_lease_cannot_recreate_it() {
    let fx = two_installs();
    let root = &fx.main_dir;
    let git = gb();
    g(
        root,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/master:refs/remotes/origin/master",
        ],
    );
    let tip = g(root, &["rev-parse", "HEAD"]);
    g(&fx.origin, &["update-ref", "-d", "refs/heads/dev"]);
    let result =
        git_sync::push_refs_checked(&git, root, REMOTE, &[(&tip, "dev", Some(&tip))]).unwrap();
    assert!(matches!(result[0].1, PushOutcome::RejectedNonFastForward));
    git_sync::fetch_shared_heads(&git, root).unwrap();
    assert!(git_sync::rev_parse(&git, root, "refs/remotes/origin/dev")
        .unwrap()
        .is_none());
    assert!(fx.remote_rev("dev").is_none());
    g(&fx.origin, &["update-ref", "refs/heads/dev", &tip]);
    git_sync::fetch_shared_heads(&git, root).unwrap();
    assert_eq!(
        git_sync::rev_parse(&git, root, "refs/remotes/origin/dev")
            .unwrap()
            .as_deref(),
        Some(tip.as_str())
    );
}

#[test]
fn a_prepared_first_publication_is_not_a_deleted_owner_branch() {
    let fx = two_installs();
    let git = gb();
    let root = &fx.main_dir;
    g(&fx.origin, &["update-ref", "-d", "refs/heads/dev"]);
    git_sync::fetch_shared_heads(&git, root).unwrap();
    enable_shared_mode(&fx.main_db, &git, fx.main_repo, false).unwrap();
    let mut pass = run_phase_a(&fx.main_db, Some(&git), Some(fx.project_id));
    // The first commit succeeds locally, while its push is deferred.
    for p in &mut pass.passes {
        p.net_ok = false;
    }
    pass.finish(&fx.main_db, Some(&git));
    assert!(fx.remote_rev("dev").is_none());
    assert!(git_sync::blob_sha_at(&git, root, "dev", STRUCTURE_REL_PATH)
        .unwrap()
        .is_some());
    fx.sync_main();
    assert!(fx.remote_file("dev", STRUCTURE_REL_PATH).is_some());
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
fn only_a_fresh_owner_pass_activates_chronology_once() {
    let fx = two_installs();
    fx.enable_main();
    let git = gb();
    let pass = || run_phase_a(&fx.main_db, Some(&git), Some(fx.project_id));
    let mut stale = pass();
    for p in &mut stale.passes {
        p.fetched = false;
    }
    stale.finish_with_activation(&fx.main_db, Some(&git), true);
    assert!(fx.remote_file("dev", PROTOCOL_PATH).is_none());
    let out = pass().finish_with_activation(&fx.main_db, Some(&git), true);
    assert!(fx.remote_file("dev", PROTOCOL_PATH).is_some(), "{out:?}");
    let activation = fx.remote_rev("dev").unwrap();
    let out = fixture_activate_chronology(&fx.main_db, &git, fx.main_repo).unwrap();
    assert!(out.commit.is_none());
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(activation.as_str()));
    let count = fx
        .main_db
        .list_sync_events(100, 0)
        .unwrap()
        .into_iter()
        .filter(|e| {
            e.details
                .as_deref()
                .is_some_and(|d| d.contains("chronology_activated") && d.contains(&activation))
        })
        .count();
    assert_eq!(count, 1);
}

/// T-000266: the activation commit carries the protocol file and the
/// baseline-stamped ledgers onto dev, and the gate blocks until every
/// participant publishes a chronology-capable version.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn activation_writes_protocol_and_baseline_ledgers() {
    let fx = two_installs();
    fx.make_participant_via_syncs();
    // The fleet still runs the pre-chronology build: the gate must block.
    // The syncs publish the binary's own version, which is 1.25.0+ since
    // the chronology release itself — the pre-chronology fleet is
    // simulated explicitly, or the test breaks on every version bump.
    for login in ["owner", "helper"] {
        write(
            &fx.main_dir,
            &format!(".sdh/app-versions/{}.json", login),
            "{\"app_version\":\"1.24.6\"}\n",
        );
    }
    g(&fx.main_dir, &["add", ".sdh/app-versions"]);
    g(
        &fx.main_dir,
        &["commit", "-q", "-m", "pre-chronology versions"],
    );
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    let gate = fixture_gate(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(!gate.active);
    assert!(
        !gate.ready,
        "1.24.x participants must not pass the gate: {:?}",
        gate.blockers
    );
    assert!(!gate.blockers.is_empty());
    // Both installs upgrade: their version files on dev say 1.25.0.
    for login in ["owner", "helper"] {
        write(
            &fx.main_dir,
            &format!(".sdh/app-versions/{}.json", login),
            "{\"app_version\":\"1.25.0\"}\n",
        );
    }
    // Real content to baseline-stamp: two live rows in docs/todo.md.
    write(
        &fx.main_dir,
        "docs/todo.md",
        &todo(&["T-000001", "T-000002"]),
    );
    // T-000273 artifact baseline coverage: two whole-file artifacts.
    let ack = "docs/InOutBox/outbox/helper/ANNOUNCE-001_test.md.ack/helper";
    write(&fx.main_dir, ack, "");
    g(&fx.main_dir, &["add", "-f", ack]);
    // The first has no ledger at all — activation must baseline-stamp it.
    write(
        &fx.main_dir,
        "docs/backend-requirements/REQ-001_fresh.md",
        "# REQ-001\n\nfresh artifact\n",
    );
    // The second carries an honest pre-activation ledger whose stamp
    // matches its content — activation must NOT rewrite honest time.
    let donor_time = unix_now() + 60;
    let honest_content = "# REQ-002\n\nhonestly stamped\n";
    write(
        &fx.main_dir,
        "docs/backend-requirements/REQ-002_honest.md",
        honest_content,
    );
    {
        use crate::sync::edit_clocks::{
            ledger_file_name, value_hash, ClockEntry, ClockLedger, CLOCKS_DIR, FILE_KEY,
        };
        let rel = "docs/backend-requirements/REQ-002_honest.md";
        let mut l = ClockLedger::new(rel);
        l.entries.insert(
            FILE_KEY.to_string(),
            ClockEntry {
                h: value_hash(honest_content.as_bytes()),
                t: donor_time,
                src: "honestpast".to_string(),
                del: false,
            },
        );
        let clock_rel = format!("{}/{}", CLOCKS_DIR, ledger_file_name(rel));
        // Only the fetched helper tip holds these two honest ledgers.
        // The union needs no new stamps but dev still needs their bytes.
        let mut rows = ClockLedger::new("docs/todo.md");
        crate::sync::clock_stamp::stamp_file_baseline(
            kind_for_path("docs/todo.md").unwrap(),
            &todo(&["T-000001", "T-000002"]),
            &mut rows,
            donor_time,
            "honestpast",
        );
        let changes = vec![
            FileChange {
                rel_path: clock_rel.into(),
                content: Some(FileContent::Bytes(l.serialize().unwrap().into_bytes())),
            },
            FileChange {
                rel_path: CLOCK_REL.into(),
                content: Some(FileContent::Bytes(rows.serialize().unwrap().into_bytes())),
            },
        ];
        let parent = fx.remote_rev("helper-dev").unwrap();
        g(&fx.main_dir, &["fetch", "-q", "origin"]);
        let packed = git_sync::commit_files_onto_rev(
            &gb(),
            &fx.main_dir,
            &parent,
            &changes,
            "helper evidence",
            "helper",
            "h@example.com",
        )
        .unwrap()
        .unwrap();
        g(
            &fx.main_dir,
            &[
                "push",
                "-q",
                "origin",
                &format!("{packed}:refs/heads/helper-dev"),
            ],
        );
    }
    g(
        &fx.main_dir,
        &[
            "add",
            ".sdh/app-versions",
            "docs/todo.md",
            "docs/backend-requirements",
        ],
    );
    g(&fx.main_dir, &["commit", "-q", "-m", "versions"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    let gate = fixture_gate(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(gate.ready, "blockers: {:?}", gate.blockers);
    let structure = get_repo_structure(&fx.main_db, Some(&gb()), fx.main_repo)
        .unwrap()
        .unwrap();
    assert!(!clock_migration_allowed(
        &gb(),
        &fx.main_dir,
        "origin/dev",
        &structure
    ));
    // Activate.
    let out = fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(out.commit.is_some());
    // The protocol file rides dev now.
    let protocol = g(&fx.main_dir, &["show", "dev:.sdh/protocol.json"]);
    let ack_clock = format!(
        "{}/{}",
        crate::sync::edit_clocks::CLOCKS_DIR,
        crate::sync::edit_clocks::ledger_file_name(ack)
    );
    assert!(git_sync::blob_sha_at(&gb(), &fx.main_dir, "dev", ack)
        .unwrap()
        .is_some());
    assert!(
        git_sync::blob_sha_at(&gb(), &fx.main_dir, "dev", &ack_clock)
            .unwrap()
            .is_none()
    );
    assert!(protocol.contains("\"chronology\""), "{}", protocol);
    assert!(protocol.contains("baseline_commit"), "{}", protocol);
    // The ledger of docs/todo.md carries a baseline stamp of its rows.
    let ledger = g(
        &fx.main_dir,
        &["show", "dev:.sdh/edit-clocks/docs--todo.md.json"],
    );
    assert!(ledger.contains("T-"), "ledger has row stamps: {}", ledger);
    assert!(ledger.contains("__structure__"), "{}", ledger);
    assert!(
        ledger.contains("honestpast"),
        "helper-only row stamp was replaced"
    );
    // Whole-file artifacts: the ledger-less one got a baseline file-key
    // stamp of its content hash...
    let fresh_clock = g(
        &fx.main_dir,
        &[
            "show",
            "dev:.sdh/edit-clocks/docs--backend-requirements--REQ-001_fresh.md.json",
        ],
    );
    assert!(fresh_clock.contains("\"file\""), "{}", fresh_clock);
    assert!(!fresh_clock.is_empty());
    {
        use crate::sync::edit_clocks::{value_hash, ClockLedger, FILE_KEY};
        let l = ClockLedger::parse(fresh_clock.as_bytes(), "x").unwrap();
        let e = l.get(FILE_KEY).expect("file key");
        assert!(!e.del);
        assert_eq!(
            e.h,
            value_hash("# REQ-001\n\nfresh artifact\n".as_bytes()),
            "the baseline stamps the dev content hash"
        );
    }
    // ...and the honestly stamped one kept its original early time —
    // activation never rewrites honest stamps.
    let honest_clock = g(
        &fx.main_dir,
        &[
            "show",
            "dev:.sdh/edit-clocks/docs--backend-requirements--REQ-002_honest.md.json",
        ],
    );
    {
        use crate::sync::edit_clocks::{ClockLedger, FILE_KEY};
        let l = ClockLedger::parse(honest_clock.as_bytes(), "x").unwrap();
        let e = l.get(FILE_KEY).expect("file key");
        assert_eq!(e.t, donor_time, "honest stamp preserved: {:?}", e);
        assert_eq!(e.src, "honestpast");
    }
    // The gate now reports active.
    let gate = fixture_gate(&fx.main_db, &gb(), fx.main_repo).unwrap();
    assert!(gate.active, "activation visible through the refs");
    assert!(!gate.ready);
    // A second activation creates no new baseline.
    assert!(
        fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo)
            .unwrap()
            .commit
            .is_none()
    );

    let out = fx.sync_main();
    let owner_marker = fx.remote_file("dev", PROTOCOL_PATH).unwrap();
    assert_eq!(
        fx.remote_file("helper-dev", PROTOCOL_PATH).as_deref(),
        Some(owner_marker.as_str()),
        "{:?}",
        out.issues
    );
    let clock = ".sdh/edit-clocks/docs--backend-requirements--REQ-001_fresh.md.json";
    assert_eq!(
        fx.remote_file("helper-dev", clock),
        fx.remote_file("dev", clock)
    );
    fx.sync_helper();
    assert_eq!(
        fs::read_to_string(fx.helper_dir.join(PROTOCOL_PATH))
            .unwrap()
            .trim(),
        owner_marker.trim()
    );
    // A contributor's worktree edit must neither replace the owner's
    // marker on dev nor feed back into their own published branch.
    write(&fx.helper_dir, PROTOCOL_PATH, "not an activation");
    fx.sync_helper();
    for b in ["helper-dev", "dev"] {
        assert_eq!(
            fx.remote_file(b, PROTOCOL_PATH).as_deref(),
            Some(owner_marker.as_str())
        );
    }
}

#[test]
#[ignore = "spawns git: slow on Windows; run with --include-ignored"]
fn corrupt_protocol_on_either_input_halts_before_fast_forward() {
    use crate::sync::edit_clocks::render_protocol;
    let fx = two_installs();
    let d = &fx.main_dir;
    fx.enable_main();
    write(
        d,
        PROTOCOL_PATH,
        &render_protocol("2026-11-27T10:00:00Z", "abc"),
    );
    g(d, &["add", "-f", PROTOCOL_PATH]);
    g(d, &["commit", "-qm", "active"]);
    let valid = g(d, &["rev-parse", "HEAD"]);
    assert!(protocol_active_in(&gb(), d, &["HEAD^", &valid]).unwrap());
    let invalid = git_sync::commit_files_onto_rev(
        &gb(),
        d,
        &valid,
        &[FileChange {
            rel_path: PROTOCOL_PATH.into(),
            content: Some(FileContent::Bytes(b"{broken".to_vec())),
        }],
        "corrupt protocol",
        "test",
        "test@example.com",
    )
    .unwrap()
    .unwrap();
    g(
        d,
        &["push", "-q", "origin", &format!("{invalid}:refs/heads/dev")],
    );
    for pair in [[&valid, &invalid], [&invalid, &valid], [&invalid, &invalid]] {
        assert!(protocol_active_in(&gb(), d, &[pair[0], pair[1]])
            .unwrap_err()
            .contains(PROTOCOL_PATH));
    }
    assert!(protocol_active_in(&gb(), d, &["no-such-commit"]).is_err());
    let out = fx.sync_main();
    assert!(
        out.issues
            .iter()
            .any(|i| i.target.as_deref() == Some(PROTOCOL_PATH)),
        "{:?}",
        out.issues
    );
    assert_eq!(g(d, &["rev-parse", "HEAD"]), valid);
    assert_eq!(fx.remote_rev("dev").as_deref(), Some(invalid.as_str()));
    assert!(fixture_gate(&fx.main_db, &gb(), fx.main_repo).is_err());
}

/// T-000272/273: the REQ-018 fixture — the existence ping-pong the
/// lensa_code_server archaeology documented (30 delete/re-add rounds
/// between two machines) must not reoccur post-activation. The helper
/// authors a file, the owner deletes it at closure, the helper keeps
/// its stale copy — and the fleet converges: no republication, the
/// deletion reaches every branch, the passes fall silent.
#[test]
#[ignore = "spawns git: very slow on Windows (8 full sync passes); run with --include-ignored (CI does)"]
fn req018_existence_pingpong_does_not_reoccur() {
    const REQ: &str = "docs/backend-requirements/REQ-999_pingpong.md";
    let fx = two_installs();
    fx.make_participant_via_syncs();
    // Upgrade the fleet and activate — the same path the activation
    // test walks.
    for login in ["owner", "helper"] {
        write(
            &fx.main_dir,
            &format!(".sdh/app-versions/{}.json", login),
            "{\"app_version\":\"1.25.0\"}\n",
        );
    }
    g(&fx.main_dir, &["add", ".sdh/app-versions"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "versions"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    fixture_activate_chronology(&fx.main_db, &gb(), fx.main_repo).unwrap();
    fx.sync_helper();

    // Step 1: the helper authors the file — it publishes to dev.
    write(&fx.helper_dir, REQ, "the request body\n");
    fx.sync_helper();
    fx.sync_main();
    assert!(
        git_sync::blob_sha_at(&gb(), &fx.main_dir, "dev", REQ)
            .unwrap()
            .is_some(),
        "the file publishes pre-deletion"
    );

    // Step 2: the owner deletes it at closure — the tombstone stamps
    // in the same commit as the deletion.
    std::fs::remove_file(fx.main_dir.join(REQ)).unwrap();
    fx.sync_main();
    assert!(
        git_sync::blob_sha_at(&gb(), &fx.main_dir, "dev", REQ)
            .unwrap()
            .is_none(),
        "the deletion lands in dev"
    );

    // Step 3: the helper still holds the stale copy — the ping-pong
    // condition exactly. Its publish pass must hold the copy back.
    assert!(
        fx.helper_dir.join(REQ).exists(),
        "the fixture premise: the helper never saw the deletion"
    );
    fx.sync_helper();
    fx.sync_main();
    assert!(
        git_sync::blob_sha_at(&gb(), &fx.main_dir, "dev", REQ)
            .unwrap()
            .is_none(),
        "the stale copy must not republish — the oscillation is dead"
    );

    // Step 4: the deletion propagates into the helper's own branch —
    // the channel whose absence littered REQ-065 forever.
    fx.sync_main();
    assert!(
        git_sync::blob_sha_at(&gb(), &fx.main_dir, "helper-dev", REQ)
            .unwrap()
            .is_none(),
        "the deletion reaches the participant branch"
    );

    // Step 5: the helper's next pass merges its branch — the stale
    // copy leaves the work tree.
    fx.sync_helper();
    assert!(
        !fx.helper_dir.join(REQ).exists(),
        "the stale copy leaves the helper's work tree through the merge"
    );

    // Step 6: quiescence — passes with nothing to say say nothing.
    let count = |dir: &Path, rev: &str| -> String { g(dir, &["rev-list", "--count", rev]) };
    let before = count(&fx.main_dir, "dev");
    fx.sync_main();
    fx.sync_helper();
    fx.sync_main();
    let after = count(&fx.main_dir, "dev");
    assert_eq!(before, after, "converged means silent");
}

#[test]
fn the_driver_merge_reads_clocks_from_the_refs() {
    use crate::sync::clock_stamp::stamp_file_delta;
    use crate::sync::edit_clocks::ClockLedger;
    use crate::sync::merge_by_id::SharedFileKind;
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    let base = todo(&["T-000001"]);
    write(d, "docs/todo.md", &base);
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "base"]);
    g(d, &["checkout", "-q", "-b", "other"]);
    let theirs = base.replace("| open |", "| done |");
    write(d, "docs/todo.md", &theirs);
    let mut lth = ClockLedger::new("docs/todo.md");
    stamp_file_delta(
        SharedFileKind::Todo,
        &base,
        &theirs,
        &mut lth,
        200,
        "src-theirs",
    );
    write(d, CLOCK_REL, &lth.serialize().unwrap());
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "theirs done"]);
    g(d, &["checkout", "-q", "dev"]);
    let ours = base.replace("| open |", "| review |");
    write(d, "docs/todo.md", &ours);
    let mut lou = ClockLedger::new("docs/todo.md");
    stamp_file_delta(
        SharedFileKind::Todo,
        &base,
        &ours,
        &mut lou,
        100,
        "src-ours",
    );
    write(d, CLOCK_REL, &lou.serialize().unwrap());
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "ours review"]);
    let (merged, _diags) = merge_shared_with_history_clocked(
        &gb(),
        d,
        "docs/todo.md",
        base.as_bytes(),
        ours.as_bytes(),
        theirs.as_bytes(),
        "HEAD",
        "other",
    )
    .unwrap();
    assert!(
        merged.contains("| done |"),
        "their later stamp:
{}",
        merged
    );
    assert!(!merged.contains("| review |"));
}

/// Base holds the marker; we deleted it; the remote deleted and re-added
/// the same bytes. ort's endpoint diff reads "theirs == base" and lets
/// our deletion win — the post-merge adoption must still land the
/// remote's re-add in the worktree (the `.ack` re-drop lane, T-000245).
#[test]
fn a_remote_re_add_hidden_by_an_equal_endpoint_is_adopted_by_the_merge() {
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    legacy_ack_clock(d, "docs/InOutBox/inbox/ms/A.md.ack/helper", true);
    write(d, "docs/InOutBox/inbox/ms/A.md", "v2\n");
    write(d, "docs/InOutBox/inbox/ms/A.md.ack/helper", "");
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "base"]);
    g(d, &["checkout", "-q", "-b", "rtmp"]);
    g(d, &["rm", "-rq", "docs/InOutBox/inbox/ms/A.md.ack"]);
    g(d, &["commit", "-q", "-m", "remote delete"]);
    write(d, "docs/InOutBox/inbox/ms/A.md.ack/helper", "");
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "remote re-add"]);
    let remote = g(d, &["rev-parse", "HEAD"]);
    g(d, &["checkout", "-q", "dev"]);
    g(d, &["rm", "-rq", "docs/InOutBox/inbox/ms/A.md.ack"]);
    g(d, &["commit", "-q", "-m", "our delete"]);
    g(d, &["update-ref", "refs/remotes/origin/dev", &remote]);
    let spec = vec!["docs/InOutBox/".to_string()];
    let ff = ff_current(
        &gb(),
        d,
        "origin/dev",
        &spec,
        Role::Main,
        "Owner",
        "dev",
        true,
        false,
        None,
    )
    .unwrap();
    assert!(matches!(ff, FfResult::Merged));
    assert!(d.join("docs/InOutBox/inbox/ms/A.md.ack/helper").is_file());
}

/// Same graph without the remote's re-add: the file at the remote tip is
/// the base version we retracted — the merge must NOT adopt it back.
#[test]
fn a_merge_does_not_adopt_a_remote_copy_we_retracted() {
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    legacy_ack_clock(d, "docs/InOutBox/inbox/ms/A.md.ack/helper", false);
    write(d, "docs/InOutBox/inbox/ms/A.md", "v2\n");
    write(d, "docs/InOutBox/inbox/ms/A.md.ack/helper", "");
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "base"]);
    g(d, &["checkout", "-q", "-b", "rtmp"]);
    let rel = "docs/InOutBox/inbox/ms/B.md";
    let bytes = "unrelated\n";
    write(d, rel, bytes);
    let mut ledger = crate::sync::edit_clocks::ClockLedger::new(rel);
    crate::sync::clock_stamp::stamp_whole_file_change(
        None,
        Some(bytes.as_bytes()),
        &mut ledger,
        200,
        "remote",
    );
    write(
        d,
        &crate::sync::edit_clocks::ledger_path(rel),
        &ledger.serialize().unwrap(),
    );
    g(d, &["add", "-A"]);
    g(d, &["commit", "-q", "-m", "remote work elsewhere"]);
    let remote = g(d, &["rev-parse", "HEAD"]);
    g(d, &["checkout", "-q", "dev"]);
    g(d, &["rm", "-rq", "docs/InOutBox/inbox/ms/A.md.ack"]);
    g(d, &["commit", "-q", "-m", "our delete"]);
    g(d, &["update-ref", "refs/remotes/origin/dev", &remote]);
    let spec = vec!["docs/InOutBox/".to_string()];
    let ff = ff_current(
        &gb(),
        d,
        "origin/dev",
        &spec,
        Role::Main,
        "Owner",
        "dev",
        true,
        false,
        None,
    )
    .unwrap();
    assert!(matches!(ff, FfResult::Merged));
    assert!(!d.join("docs/InOutBox/inbox/ms/A.md.ack/helper").exists());
    assert!(d.join("docs/InOutBox/inbox/ms/B.md").is_file());
}

#[test]
fn one_unreadable_old_version_does_not_spoil_the_per_row_base() {
    let s0 = todo(&["T-000001", "T-000002"]);
    let k = todo(&["T-000002"]);
    let got = plumb_lineages(&["<binary>", &s0, &k, &s0, &k], &[&s0, &k, &s0]);
    assert!(!got.contains("T-000001"), "resurrected:\n{}", got);
    assert!(got.contains("T-000002"));
}

#[test]
fn a_repeating_history_keeps_a_byte_identical_row_we_re_added() {
    // Our history is one re-add past the branch's tip (S0 again, same bytes
    // as the first time): the row is ours to add back, not a deletion.
    let s0 = todo(&["T-000001", "T-000002"]);
    let k = todo(&["T-000002"]);
    let got = plumb_lineages(&[&k, &s0, &k, &s0], &[&k, &s0, &k]);
    assert!(got.contains("T-000001"), "re-added row lost:\n{}", got);
    assert!(got.contains("T-000002"));
}

/// T-000245: both histories held `rel` once (same bytes) and `other`
/// dropped it — the shape an `.ack/<key>` marker leaves after a revision
/// reset. `saw_deletion` merges the deletion into HEAD first (the merge
/// base then lacks the file) and re-creates it in the work tree; `false`
/// keeps the marker tracked on HEAD (this checkout never saw the reset).
fn plumb_recreated_file(saw_deletion: bool) -> Option<String> {
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    let rel = "docs/InOutBox/inbox/ms/ANNOUNCE-001_x.md.ack/helper";
    legacy_ack_clock(d, rel, saw_deletion);
    write(d, rel, "");
    g(d, &["add", rel, ".sdh"]);
    g(d, &["commit", "-q", "-m", "v1 ack"]);
    if saw_deletion {
        // The reset is an ancestor of HEAD: dev deleted the file before
        // `other` branched off, so the merge base holds no copy of it.
        g(d, &["rm", "-q", rel]);
        g(d, &["commit", "-q", "-m", "reset"]);
        g(d, &["checkout", "-q", "-b", "other"]);
        g(d, &["checkout", "-q", "dev"]);
        write(d, rel, "");
    } else {
        // The stale case: `other` deleted the file while this checkout
        // still tracks the old copy — its bytes equal the merge base's.
        g(d, &["checkout", "-q", "-b", "other"]);
        g(d, &["rm", "-q", rel]);
        g(d, &["commit", "-q", "-m", "reset"]);
        g(d, &["checkout", "-q", "dev"]);
    }
    let spec = vec!["docs/InOutBox".to_string()];
    plumb_into_branch(&gb(), d, "other", &spec, "me", &[], &None, &mut Vec::new()).unwrap();
    if g(d, &["ls-tree", "--name-only", "other", "--", rel]).is_empty() {
        None
    } else {
        Some(g(d, &["show", &format!("other:{}", rel)]))
    }
}

/// A v1.25.0 writer can leave file-level evidence for an ack. Exercise
/// the actual active protocol and an entry contradicting revision history.
fn legacy_ack_clock(d: &Path, path: &str, deleted: bool) {
    use crate::sync::edit_clocks::{
        ledger_file_name, render_protocol, value_hash, ClockEntry, ClockLedger, CLOCKS_DIR,
        FILE_KEY,
    };
    write(
        d,
        ".sdh/protocol.json",
        &render_protocol("2026-11-27T00:00:00Z", "abc"),
    );
    let mut ledger = ClockLedger::new(path);
    ledger.stamp(
        FILE_KEY,
        ClockEntry {
            t: 100,
            src: "legacy".into(),
            del: deleted,
            h: if deleted {
                String::new()
            } else {
                value_hash(b"")
            },
        },
    );
    write(
        d,
        &format!("{CLOCKS_DIR}/{}", ledger_file_name(path)),
        &ledger.serialize().unwrap(),
    );
}

#[test]
fn a_byte_identical_file_recreated_after_its_deletion_republishes() {
    // The deletion is an ancestor of HEAD — the file is absent at the
    // merge base — so identical bytes mean fresh intent, not a stale
    // copy: without this a re-acknowledgement can never leave the install.
    assert_eq!(plumb_recreated_file(true).as_deref(), Some(""));
}

#[test]
fn a_still_tracked_copy_the_branch_deleted_stays_deleted() {
    // Same bytes, but the file is still at the merge base: this checkout
    // never saw the deletion — the branch's deletion wins.
    assert_eq!(plumb_recreated_file(false), None);
}

fn done_md(ids: &[&str]) -> String {
    let mut s = String::from("## 2026-10-20\n\n");
    for id in ids {
        s.push_str(&format!("- {} | task {} | v1.0.0\n", id, id));
    }
    s
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_task_moved_to_done_stays_moved_and_nothing_resurrects() {
    let fx = two_installs();
    fx.make_participant();
    // The helper's task reaches origin's dev and helper-dev.
    write(&fx.helper_dir, "docs/todo.md", &todo(&["T-500000"]));
    fx.sync_helper();
    fx.sync_main(); // dev fast-forwards; main gets its copy of helper-dev
                    // The owner adds a task; it is plumbed into helper-dev.
    write(
        &fx.main_dir,
        "docs/todo.md",
        &todo(&["T-000001", "T-500000"]),
    );
    fx.sync_main();
    assert!(fx
        .remote_file("helper-dev", "docs/todo.md")
        .unwrap()
        .contains("T-000001"));
    fx.sync_helper(); // fast-forwards onto it

    // The owner finishes T-000001: it leaves todo and enters done.
    write(&fx.main_dir, "docs/todo.md", &todo(&["T-500000"]));
    write(&fx.main_dir, "docs/done.md", &done_md(&["T-000001"]));
    fx.sync_main();
    for branch in ["dev", "helper-dev"] {
        let t = fx.remote_file(branch, "docs/todo.md").unwrap();
        assert!(
            !t.contains("T-000001"),
            "{} todo resurrected it:\n{}",
            branch,
            t
        );
        assert!(
            fx.remote_file(branch, "docs/done.md")
                .unwrap()
                .contains("T-000001"),
            "{} lacks it in done",
            branch
        );
    }

    // The helper still has the stale todo and adds a row of its own; its
    // sync must neither bring T-000001 back to dev nor lose the new row.
    let stale = fs::read_to_string(fx.helper_dir.join("docs/todo.md")).unwrap();
    assert!(stale.contains("T-000001"));
    write(
        &fx.helper_dir,
        "docs/todo.md",
        &format!("{}{}", stale, task("T-500001")),
    );
    fx.sync_helper();
    let dev_todo = fx.remote_file("dev", "docs/todo.md").unwrap();
    assert!(
        dev_todo.contains("T-500001"),
        "the new row arrives:\n{}",
        dev_todo
    );
    assert!(
        !dev_todo.contains("T-000001"),
        "no resurrection:\n{}",
        dev_todo
    );

    // And the owner's next sync does not bounce it back either.
    fx.sync_main();
    for branch in ["dev", "helper-dev"] {
        let t = fx.remote_file(branch, "docs/todo.md").unwrap();
        assert!(
            !t.contains("T-000001"),
            "{} after the owner's sync:\n{}",
            branch,
            t
        );
        assert!(
            t.contains("T-500001"),
            "{} lost the new row:\n{}",
            branch,
            t
        );
        assert!(fx
            .remote_file(branch, "docs/done.md")
            .unwrap()
            .contains("T-000001"));
    }
    let mine = fs::read_to_string(fx.main_dir.join("docs/todo.md")).unwrap();
    assert!(!mine.contains("T-000001") && mine.contains("T-500001"));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_first_sync_with_a_dirty_bugs_file_keeps_the_local_work() {
    let fx = two_installs();
    fx.make_participant();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    owner_bug(&fx, 1, "original", "created", 0);
    crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
    fx.sync_main();
    // The helper gets HEAD by hand, so its first shared sync meets a
    // migrated repo whose HEAD has the file.
    g(&fx.helper_dir, &["fetch", "-q", "origin"]);
    g(
        &fx.helper_dir,
        &["merge", "-q", "--ff-only", "origin/helper-dev"],
    );
    fx.helper_db
        .set_bugs_migrated_at(fx.helper_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    // Uncommitted UI work: an edit of the owner's bug and a new bug.
    let hb = fx
        .helper_db
        .insert_bug(
            fx.helper_repo,
            1,
            "2026-10-01T00:00:00Z",
            "ui edited",
            "major",
            "logic",
            "created",
            0,
            None,
            None,
        )
        .unwrap();
    fx.helper_db
        .insert_bug_event(hb.id, "created", None, Some("created"), &hb.created_at)
        .unwrap();
    let new = fx
        .helper_db
        .insert_bug(
            fx.helper_repo,
            500000,
            "2026-10-02T00:00:00Z",
            "ui created",
            "minor",
            "other",
            "created",
            0,
            None,
            None,
        )
        .unwrap();
    fx.helper_db
        .insert_bug_event(new.id, "created", None, Some("created"), &new.created_at)
        .unwrap();
    crate::sync::bugs::regenerate_bugs_md(&fx.helper_db, fx.helper_repo).unwrap();

    fx.sync_helper();
    let got = |id: &str| {
        fx.helper_db
            .get_bug_by_display_id(fx.helper_repo, id)
            .unwrap()
            .unwrap()
    };
    assert_eq!(got("B-000001").description, "ui edited");
    assert_eq!(got("B-500000").description, "ui created");
    let imp = ss::read_shared_import(&fx.helper_db, fx.helper_repo);
    assert!(
        imp.blobs.contains_key("docs/bug-reports.md"),
        "HEAD is recorded as the baseline"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn refused_rows_are_reported_and_hold_the_reconcile_back_for_one_pass() {
    let fx = two_installs();
    fx.make_participant();
    fx.main_db
        .set_bugs_migrated_at(fx.main_repo, "2026-10-01T00:00:00Z")
        .unwrap();
    owner_bug(&fx, 1, "fine", "created", 0);
    crate::sync::bugs::regenerate_bugs_md(&fx.main_db, fx.main_repo).unwrap();
    fx.sync_main();

    g(&fx.helper_dir, &["fetch", "-q", "origin"]);
    let wt = fx._tmp.path().join("wt2");
    g(
        &fx.helper_dir,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "tmpdev2",
            wt.to_str().unwrap(),
            "origin/dev",
        ],
    );
    let text = fs::read_to_string(wt.join("docs/bug-reports.md")).unwrap()
        + "- B-500001 | 2026-10-03 | good | major | logic | created | 0 |\n"
        + "- B-500002 | 2026-10-03 | bad | huge | logic | created | 0 |\n";
    write(&wt, "docs/bug-reports.md", &text);
    g(&wt, &["add", "docs/bug-reports.md"]);
    g(
        &wt,
        &[
            "commit",
            "-q",
            "-m",
            "chore(sdh-sync): sync shared files\n\nSDH-Participant: helper",
        ],
    );
    g(&wt, &["push", "-q", "origin", "tmpdev2:dev"]);

    let out = fx.sync_main();
    assert!(
        codes(&out).contains(&Code::ManagedFileFailed),
        "reported: {:?}",
        out.issues
    );
    let detail = out
        .issues
        .iter()
        .find_map(|i| i.detail.clone())
        .unwrap_or_default();
    assert!(detail.contains("B-500002"), "{}", detail);
    let main = |id: &str| fx.main_db.get_bug_by_display_id(fx.main_repo, id).unwrap();
    assert!(main("B-500001").is_some(), "the good row is imported");
    assert!(main("B-500002").is_none());
    // The reconcile was held back: the incoming file is not rewritten yet.
    let file = fs::read_to_string(fx.main_dir.join("docs/bug-reports.md")).unwrap();
    assert!(file.contains("B-500002"));
    // The same problem is not reported again, and the next pass reconciles.
    let again = fx.sync_main();
    assert!(!codes(&again).contains(&Code::ManagedFileFailed));
    let file = fs::read_to_string(fx.main_dir.join("docs/bug-reports.md")).unwrap();
    assert!(!file.contains("B-500002"));
}

// ----- T-000244: markers leave the shared branches as deletions only -----

/// A commit this app could have made itself: the sync subject, the
/// participant trailer and the SDH author, so a recipient branch still reads
/// as holding nothing but our own sync commits.
fn commit_as_sdh(dir: &Path, login: &str) {
    g(dir, &["add", "-A", "."]);
    g(
            dir,
            &[
                "-c",
                "user.name=Solo Dev Hub",
                "-c",
                "user.email=noreply@solodevhub.app",
                "commit",
                "-q",
                "-m",
                &format!(
                    "chore(sdh-sync): sync shared files\n\nShared project files merged and synced by Solo Dev Hub.\n\nSDH-Participant: {}",
                    login
                ),
            ],
        );
}

/// The marker files a branch still tracks in the bare remote.
fn remote_markers(fx: &TwoInstalls, branch: &str) -> Vec<String> {
    use std::process::Command;
    let out = Command::new("git")
        .args([
            "ls-tree",
            "-r",
            "--name-only",
            branch,
            "--",
            "docs/sdh_skills/",
        ])
        .current_dir(&fx.origin)
        .output()
        .unwrap()
        .stdout;
    String::from_utf8_lossy(&out)
        .lines()
        .filter(|l| l.ends_with(".approved") || l.ends_with(".conflict"))
        .map(|l| l.to_string())
        .collect()
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn main_delivers_a_marker_deletion_from_his_current_branch() {
    let fx = two_installs();
    fx.make_participant();
    // The owner's agent committed the marker together with the rule edit.
    write(&fx.main_dir, "docs/sdh_skills/sdh-alpha.md", "ALPHA\n");
    write(
        &fx.main_dir,
        "docs/sdh_skills/sdh-alpha.md.approved",
        "approved in chat\n",
    );
    g(&fx.main_dir, &["add", "-A", "."]);
    g(&fx.main_dir, &["commit", "-q", "-m", "edit + marker"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    // The refresh sweep staged the deletion; nothing else is left to commit.
    g(
        &fx.main_dir,
        &[
            "rm",
            "-q",
            "--cached",
            "docs/sdh_skills/sdh-alpha.md.approved",
        ],
    );

    let out = fx.sync_main();

    assert!(out.issues.is_empty(), "{:?}", out.issues);
    assert!(
        remote_markers(&fx, "dev").is_empty(),
        "the deletion reached the bare remote"
    );
    assert_eq!(
        fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md")
            .as_deref(),
        Some("ALPHA\n"),
        "the rule copy still travels"
    );
    assert_eq!(
        fs::read_to_string(fx.main_dir.join("docs/sdh_skills/sdh-alpha.md.approved")).unwrap(),
        "approved in chat\n",
        "the live marker is kept byte-for-byte"
    );
    // Nothing about the marker is left staged: the delivered deletion is
    // not a permanent `git status` line, and the live file is now simply
    // untracked.
    let status = g(&fx.main_dir, &["status", "--porcelain"]);
    assert!(
        !status
            .lines()
            .any(|l| l.starts_with('D') && l.contains(".approved")),
        "no staged marker deletion is left: {}",
        status
    );
    assert!(
        status.contains("?? docs/sdh_skills/sdh-alpha.md.approved"),
        "{}",
        status
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn main_never_adds_a_marker_not_even_a_modified_one() {
    let fx = two_installs();
    fx.make_participant();
    write(&fx.main_dir, "docs/sdh_skills/sdh-alpha.md", "ALPHA\n");
    write(
        &fx.main_dir,
        "docs/sdh_skills/sdh-alpha.md.approved",
        "approved\n",
    );
    g(&fx.main_dir, &["add", "-A", "."]);
    g(&fx.main_dir, &["commit", "-q", "-m", "edit + marker"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    // A live marker of another rule, and the tracked one rewritten.
    write(
        &fx.main_dir,
        "docs/sdh_skills/sdh-beta.md.approved",
        "approved\n",
    );
    fs::write(
        fx.main_dir.join("docs/sdh_skills/sdh-alpha.md.approved"),
        "MODIFIED\n",
    )
    .unwrap();

    let out = fx.sync_main();

    assert!(out.issues.is_empty(), "{:?}", out.issues);
    assert!(remote_markers(&fx, "dev").is_empty(), "nothing was added");
    assert!(
        fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md")
            .is_some(),
        "the copy itself still travels"
    );
    assert_eq!(
        fs::read_to_string(fx.main_dir.join("docs/sdh_skills/sdh-alpha.md.approved")).unwrap(),
        "MODIFIED\n",
        "the local marker keeps its new text"
    );
    assert!(fx
        .main_dir
        .join("docs/sdh_skills/sdh-beta.md.approved")
        .exists());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn main_plumbs_a_marker_deletion_into_a_participants_branch() {
    let fx = two_installs();
    fx.make_participant();
    // The helper's branch carries a marker committed by a sync-shaped
    // commit; the helper's own sync swept it out of its index.
    write(&fx.helper_dir, "docs/sdh_skills/sdh-alpha.md", "ALPHA\n");
    write(
        &fx.helper_dir,
        "docs/sdh_skills/sdh-alpha.md.approved",
        "approved\n",
    );
    commit_as_sdh(&fx.helper_dir, "helper");
    g(&fx.helper_dir, &["push", "-q", "origin", "helper-dev"]);
    g(
        &fx.helper_dir,
        &[
            "rm",
            "-q",
            "--cached",
            "docs/sdh_skills/sdh-alpha.md.approved",
        ],
    );

    let out = fx.sync_main();

    assert!(out.issues.is_empty(), "{:?}", out.issues);
    assert!(
        remote_markers(&fx, "helper-dev").is_empty(),
        "the plumbed deletion reached the participant's branch"
    );
    assert!(
        fx.remote_file("helper-dev", "docs/sdh_skills/sdh-alpha.md")
            .is_some(),
        "the rule copy is not deleted with it"
    );
    assert_eq!(
        fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md"),
        None,
        "the owner never publishes a rule copy he does not have"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn contributor_delivers_a_marker_deletion_without_any_shared_content() {
    let fx = two_installs();
    fx.make_participant();
    // A contributor's checkout has no shared content at all: only the
    // deletion can travel, and it must — a branch may not keep a marker.
    write(
        &fx.helper_dir,
        "docs/sdh_skills/sdh-alpha.md.approved",
        "approved\n",
    );
    commit_as_sdh(&fx.helper_dir, "helper");
    g(&fx.helper_dir, &["push", "-q", "origin", "helper-dev"]);
    g(
        &fx.helper_dir,
        &[
            "rm",
            "-q",
            "--cached",
            "docs/sdh_skills/sdh-alpha.md.approved",
        ],
    );

    let out = fx.sync_helper();

    assert!(out.issues.is_empty(), "{:?}", out.issues);
    assert!(remote_markers(&fx, "helper-dev").is_empty());
    assert_eq!(
        fx.remote_file("helper-dev", "docs/sdh_skills/sdh-alpha.md"),
        None,
        "a contributor still publishes no rule copies"
    );
    assert!(
        fx.helper_dir
            .join("docs/sdh_skills/sdh-alpha.md.approved")
            .exists(),
        "the local marker survives the delivery"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn pending_helper_plumbs_a_marker_deletion_out_of_mains_dev() {
    let fx = two_installs();
    fx.enable_main();
    // The owner's agent committed a marker into dev before the helper joined.
    write(&fx.main_dir, "docs/sdh_skills/sdh-alpha.md", "ALPHA\n");
    write(
        &fx.main_dir,
        "docs/sdh_skills/sdh-alpha.md.conflict",
        "# Hand-back not taken: conflict\n",
    );
    g(&fx.main_dir, &["add", "-A", "."]);
    g(
        &fx.main_dir,
        &["commit", "-q", "-m", "reason file committed"],
    );
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);

    let out = fx.sync_helper();

    // A pending helper always reports its pending status; that is the only
    // issue of this pass.
    assert_eq!(
        codes(&out),
        vec![Code::SharedPendingApproval],
        "{:?}",
        out.issues
    );
    assert!(
        remote_markers(&fx, "dev").is_empty(),
        "the pending helper's sync removed the marker from dev"
    );
    assert!(
        fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md")
            .is_some(),
        "the copy stays"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_marker_deletion_keeps_the_sync_commit_shape_of_the_branch() {
    let fx = two_installs();
    fx.make_participant();
    write(&fx.main_dir, "docs/sdh_skills/sdh-alpha.md", "ALPHA\n");
    write(
        &fx.main_dir,
        "docs/sdh_skills/sdh-alpha.md.approved",
        "approved\n",
    );
    g(&fx.main_dir, &["add", "-A", "."]);
    g(&fx.main_dir, &["commit", "-q", "-m", "edit + marker"]);
    g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    g(
        &fx.main_dir,
        &[
            "rm",
            "-q",
            "--cached",
            "docs/sdh_skills/sdh-alpha.md.approved",
        ],
    );
    fx.sync_main();

    // The deletion commit has the sync subject, the SDH author and the
    // participant trailer, and touches shared paths only — so the guard
    // that keeps a recipient branch pushable still accepts the branch.
    let shown = g(
        &fx.main_dir,
        &["show", "-s", "--format=%an%n%ae%n%s", "HEAD"],
    );
    assert!(shown.contains("Solo Dev Hub"), "{}", shown);
    assert!(
        shown.contains("chore(sdh-sync): sync shared files"),
        "{}",
        shown
    );
    assert!(
        g(&fx.main_dir, &["show", "-s", "--format=%b", "HEAD"]).contains("SDH-Participant: Owner"),
        "the participant trailer is in the body"
    );
    assert!(
        g(
            &fx.main_dir,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]
        )
        .lines()
        .all(|f| f.starts_with("docs/sdh_skills/") || f.starts_with(APP_VERSIONS_REL_DIR)),
        "the commit touches shared paths only"
    );
    // And the next sync is a no-op that pushes nothing new.
    let before = fx.remote_rev("dev").unwrap();
    let again = fx.sync_main();
    assert!(again.issues.is_empty(), "{:?}", again.issues);
    assert_eq!(fx.remote_rev("dev").unwrap(), before);
}

// ----- T-000241: the rule-proposal channel -------------------------------

/// A rule both installs know — proposal validation refuses unknown
/// `sdh-*` names.
fn seed_rule(db: &AppDb) {
    db.upsert_template_file("_global", "skill.sdh-alpha.md.tmpl", "CANON", false)
        .unwrap();
}

/// The contributor's atomic create+apply — what `propose_up` commits.
fn propose(fx: &TwoInstalls, text: &str) {
    fx.helper_db
        .create_rule_proposal_txn(
            fx.helper_repo,
            "sdh-alpha.helper.json",
            "helper",
            "sdh-alpha",
            text,
            "2026-11-08T00:00:00Z",
            None,
            "Owner",
        )
        .unwrap();
}

fn proposal_dev_sha(dir: &Path) -> String {
    git_sync::blob_sha_at(
        &gb(),
        dir,
        "refs/heads/dev",
        ".sdh/rule-proposals/sdh-alpha.helper.json",
    )
    .unwrap()
    .expect("the proposal file is on dev")
}

fn dev_text(dir: &Path, path: &str) -> Option<String> {
    git_sync::show_file(&gb(), dir, "refs/heads/dev", path)
        .unwrap()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn receipt_path(rev: &str) -> String {
    format!(".sdh/rule-decisions/sdh-alpha.helper.{}.json", rev)
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn rule_delivery_resumes_when_origin_has_chronology_but_local_dev_does_not() {
    use crate::commands::rule_proposals::{queue_rule_decision, refresh_catalogs};

    let fx = two_installs();
    let git = gb();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    fx.main_db
        .set_setting("auto_sync_enabled", "false")
        .unwrap();
    if dev_text(&fx.main_dir, ".gitattributes").is_none() {
        write(&fx.main_dir, ".gitattributes", "# original attributes\n");
        g(&fx.main_dir, &["add", ".gitattributes"]);
        g(&fx.main_dir, &["commit", "-qm", "track attributes"]);
        g(&fx.main_dir, &["push", "-q", "origin", "dev"]);
    }
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    let rev = proposal_dev_sha(&fx.main_dir);
    refresh_catalogs(&fx.main_db);
    queue_rule_decision(
        &fx.main_db,
        fx.main_repo,
        "sdh-alpha",
        "helper",
        &rev,
        "accept",
    )
    .unwrap();

    let _version = maintenance::fixture_writer_version_guard(HISTORY_REPAIR_MIN_VERSION);
    maintain_chronology(&fx.helper_db, &git, fx.helper_repo);
    maintain_chronology(&fx.main_db, &git, fx.main_repo);
    assert!(
        fx.remote_file("dev", PROTOCOL_PATH).is_some(),
        "{:?}",
        maintenance_status(&fx.main_db, fx.main_repo)
    );
    assert!(dev_text(&fx.main_dir, PROTOCOL_PATH).is_none());
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    let receipt = receipt_path(&rev);
    assert!(fx.remote_file("dev", &receipt).is_none());

    let old = g(&fx.main_dir, &["rev-parse", "HEAD"]);
    let marker = edit_clocks::render_protocol("2026-01-01T00:00:00Z", &old);
    write(&fx.main_dir, PROTOCOL_PATH, &marker);
    let dev = fx.remote_rev("dev").unwrap();
    let attrs = format!(
        "{}\n# incoming attributes\n",
        fx.remote_file("dev", ".gitattributes").unwrap()
    );
    let incoming = git_sync::commit_files_onto_rev(
        &git,
        &fx.main_dir,
        &dev,
        &[FileChange {
            rel_path: ".gitattributes".into(),
            content: Some(FileContent::Bytes(attrs.as_bytes().to_vec())),
        }],
        "update attributes",
        "Test",
        "t@example.com",
    )
    .unwrap()
    .unwrap();
    g(
        &fx.main_dir,
        &[
            "push",
            "-q",
            "origin",
            &format!("{incoming}:refs/heads/dev"),
        ],
    );
    let other_attrs = "# unrelated local attribute edits\n";
    write(&fx.main_dir, ".gitattributes", other_attrs);
    write(&fx.main_dir, "README.md", "unsaved project edit\n");
    let deliver =
        || deliver_rule_proposals(&fx.main_db, &git, &repo, &fx.main_dir, "dev", true).unwrap();
    assert!(
        deliver(),
        "a chronology hold must keep the prepared intent retryable"
    );
    assert_eq!(
        fs::read_to_string(fx.main_dir.join(PROTOCOL_PATH)).unwrap(),
        marker
    );
    assert_eq!(
        fs::read(fx.main_dir.join(".gitattributes")).unwrap(),
        other_attrs.as_bytes()
    );
    assert_eq!(g(&fx.main_dir, &["rev-parse", "HEAD"]), old);
    assert!(fx.remote_file("dev", &receipt).is_none());
    write(&fx.main_dir, ".gitattributes", &attrs);

    // The same worker that retries the queue must adopt the verified
    // target and deliver, even with the stale marker and the equivalent
    // incoming attributes present; no project sync or second decision.
    for _ in 0..3 {
        if !deliver() {
            break;
        }
    }
    assert!(dev_text(&fx.main_dir, PROTOCOL_PATH).is_some());
    assert_eq!(
        fs::read(fx.main_dir.join("README.md")).unwrap(),
        b"unsaved project edit\n"
    );
    let common = git_sync::transport::git_path(&git, &fx.main_dir, "--git-common-dir").unwrap();
    assert!(fs::read_dir(common)
        .unwrap()
        .filter_map(Result::ok)
        .any(|item| {
            item.file_name()
                .to_string_lossy()
                .starts_with("sdh-activation-retry-")
                && fs::read(item.path().join(PROTOCOL_PATH))
                    .is_ok_and(|bytes| bytes == marker.as_bytes())
                && fs::read(item.path().join(".gitattributes"))
                    .is_ok_and(|bytes| bytes == attrs.as_bytes())
        }));
    assert!(fx.remote_file("dev", &receipt).is_some());
    assert_eq!(
        fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md")
            .as_deref(),
        Some("PROPOSED")
    );
    let published = fx.remote_rev("dev").unwrap();
    let (_, ledger) =
        pinned_mirror_file(&git, &fx.origin, &published, "docs/sdh_skills/sdh-alpha.md").unwrap();
    assert!(
        ledger.is_some(),
        "the published rule must carry its edit clock"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_contributor_proposal_reaches_dev_and_the_owner_lists_it() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    // The upload rode the dev branch to origin.
    let remote = fx
        .remote_file("dev", ".sdh/rule-proposals/sdh-alpha.helper.json")
        .expect("the proposal reached origin/dev");
    let wire: crate::models::RuleProposalFile = serde_json::from_str(&remote).unwrap();
    assert_eq!(wire.status, "open");
    assert_eq!(wire.text, "PROPOSED");
    assert_eq!(wire.seq, 1);
    fx.sync_main();
    // The owner records the open version once.
    assert!(fx
        .main_db
        .list_rule_events("sdh-alpha")
        .unwrap()
        .iter()
        .any(|e| e.kind == crate::db::rule_event::PROPOSED));
    // The owner-side list reads it off the local dev tip with its CAS.
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    let list =
        crate::commands::rule_proposals::list_owner_proposals(&fx.main_db, Some(&gb()), &repo)
            .unwrap();
    let p = list
        .iter()
        .find(|v| v.file_name == "sdh-alpha.helper.json")
        .expect("listed");
    assert_eq!(p.status, "open");
    assert_eq!(
        p.rev.as_deref(),
        Some(proposal_dev_sha(&fx.main_dir).as_str())
    );
    assert!(p.resolved_action.is_none());
    // The contributor's list flags the version as on dev AND origin.
    let repo = fx.helper_db.get_repository(fx.helper_repo).unwrap();
    let list = crate::commands::rule_proposals::list_contributor_proposals(
        &fx.helper_db,
        Some(&gb()),
        &repo,
    )
    .unwrap();
    let p = &list[0];
    assert!(p.on_dev, "{:?}", p);
    assert!(p.on_origin, "{:?}", p);
}

/// T-000253: the whole pipeline for real — the contributor's agent marks
/// its edited copy in the shared checkout, the install's collection turns
/// the marker into a stored proposal, and the transport carries it to the
/// owner's queue. No direct row insert: the marker is the entry point.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_contributors_marker_becomes_a_proposal_that_reaches_the_owner() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    let skills = fx.helper_dir.join("docs/sdh_skills");
    fs::create_dir_all(&skills).unwrap();
    fs::write(skills.join("sdh-alpha.md"), "PROPOSED").unwrap();
    fs::write(skills.join("sdh-alpha.md.approved"), "").unwrap();

    let report = crate::sync::skills::refresh_rules(
        &fx.helper_db,
        None,
        crate::sync::skills::RenderScope::UptakeOnly,
        None,
    );
    assert_eq!(report.proposed, vec!["sdh-alpha".to_string()]);
    assert!(!skills.join("sdh-alpha.md.approved").exists());
    let rows = fx.helper_db.list_rule_proposals(fx.helper_repo).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].file_name, "sdh-alpha.helper.json");
    assert_eq!(rows[0].text, "PROPOSED");

    fx.sync_helper();
    let remote = fx
        .remote_file("dev", ".sdh/rule-proposals/sdh-alpha.helper.json")
        .expect("the proposal reached origin/dev");
    let wire: crate::models::RuleProposalFile = serde_json::from_str(&remote).unwrap();
    assert_eq!(wire.status, "open");
    assert_eq!(wire.text, "PROPOSED");
    fx.sync_main();
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    let list =
        crate::commands::rule_proposals::list_owner_proposals(&fx.main_db, Some(&gb()), &repo)
            .unwrap();
    let p = list
        .iter()
        .find(|v| v.file_name == "sdh-alpha.helper.json")
        .expect("listed");
    assert_eq!(p.status, "open");
    assert_eq!(
        p.rev.as_deref(),
        Some(proposal_dev_sha(&fx.main_dir).as_str())
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_accepted_proposal_applies_the_canon_and_the_receipt_reaches_the_contributor() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    let rev = proposal_dev_sha(&fx.main_dir);
    let a = crate::commands::rule_proposals::decide(
        &fx.main_db,
        fx.main_repo,
        "sdh-alpha",
        "helper",
        &rev,
        "accept",
    )
    .unwrap();
    assert_eq!(a.status, "rendered", "{:?}", a);
    // Canon applied from the immutable snapshot, receipt on dev.
    assert_eq!(
        fx.main_db
            .get_template_file("_global", "skill.sdh-alpha.md.tmpl")
            .unwrap()
            .unwrap()
            .content,
        "PROPOSED"
    );
    let receipt = dev_text(&fx.main_dir, &receipt_path(&rev)).expect("receipt on dev");
    let d: crate::models::RuleDecisionFile = serde_json::from_str(&receipt).unwrap();
    assert_eq!(d.action, "accept");
    assert_eq!(d.decided_rev, rev);
    // Publish + fetch: pub_state confirms from origin — the pass that
    // pushed read origin BEFORE its own push, so the confirmation lands
    // on the next look at `refs/remotes/origin/dev` (the sweep reads the
    // same remote-tracking ref the push just updated).
    fx.sync_main();
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    sweep_rule_publications(&fx.main_db, &gb(), &repo, &fx.main_dir, "dev");
    let a = fx
        .main_db
        .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
        .unwrap()
        .unwrap();
    assert_eq!(a.pub_state, "published", "{:?}", a);
    fx.sync_helper();
    let p = fx
        .helper_db
        .get_rule_proposal(fx.helper_repo, "sdh-alpha.helper.json")
        .unwrap()
        .unwrap();
    assert_eq!(p.resolved_action.as_deref(), Some("accept"));
    assert_eq!(p.resolved_by.as_deref(), Some("owner"));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn rule_proposals_manual_acceptance_survives_behind_dev_and_publishes_in_one_project_sync() {
    use crate::commands::rule_proposals::{queue_rule_decision, refresh_catalogs};
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    let other = fx._tmp.path().join("reader");
    g(
        fx._tmp.path(),
        &[
            "clone",
            "-q",
            "--config",
            "core.autocrlf=false",
            "-b",
            "dev",
            fx.origin.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    configure(&other);
    g(&other, &["checkout", "-q", "-b", "reader-dev"]);
    let other_db = AppDb::new(fx._tmp.path().join("reader.db")).unwrap();
    other_db.set_setting("github_login", "reader").unwrap();
    seed_rule(&other_db);
    let other_repo = other_db
        .upsert_repository("Owner/api", None, None, None, None, None)
        .map(|r| other_db.bump_repo_id(r.id))
        .unwrap();
    other_db
        .set_repo_local_path(other_repo, Some(other.to_str().unwrap()))
        .unwrap();
    other_db
        .set_autocommit_branch(other_repo, Some("reader-dev"))
        .unwrap();
    write(
        &fx.main_dir,
        ".sdh/requests/reader.json",
        "{\"login\":\"reader\",\"branch\":\"reader-dev\"}",
    );
    approve_join_request(&fx.main_db, Some(&gb()), fx.main_repo, "reader").unwrap();
    sync_once(&other_db);
    fx.catch_up_main();
    fx.main_db
        .set_repo_rule_proposals_mode(fx.main_repo, "manual")
        .unwrap();
    fx.main_db
        .set_setting("auto_sync_enabled", "false")
        .unwrap();
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    push_onto_remote_dev(&fx, "note.txt", "fetched but not merged\n", "helper-dev");
    g(&fx.main_dir, &["fetch", "-q", "origin"]);
    refresh_catalogs(&fx.main_db);
    let rev = proposal_dev_sha(&fx.main_dir);
    let local = g(&fx.main_dir, &["rev-parse", "dev"]);
    assert!(matches!(
        dev_write_tip(&gb(), &fx.main_dir, "dev").unwrap(),
        DevWriteTip::Blocked
    ));
    let guard = specs_policy_guard(fx.main_repo);
    let held = guard.lock().unwrap();
    let a = std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::channel();
        let fx = &fx;
        let rev = &rev;
        let queue = scope.spawn(move || {
            let _ = send.send(queue_rule_decision(
                &fx.main_db,
                fx.main_repo,
                "sdh-alpha",
                "helper",
                rev,
                "accept",
            ));
        });
        let result = receive.recv_timeout(Duration::from_millis(500));
        drop(held);
        queue.join().unwrap();
        result
            .expect("recording the decision must not wait for the Git lock")
            .unwrap()
    });
    assert_eq!(a.status, "prepared");
    assert_eq!(g(&fx.main_dir, &["rev-parse", "dev"]), local);
    assert!(fx.remote_file("dev", &receipt_path(&rev)).is_none());
    let home = tempfile::tempdir().unwrap();
    let outcome = super::super::project_sync::run_project_sync_in(
        &fx.main_db,
        fx.project_id,
        Some(home.path().into()),
    )
    .unwrap();
    assert!(
        outcome
            .errors
            .iter()
            .all(|e| !format!("{e:?}").contains("shared_blocked")),
        "{outcome:?}"
    );
    assert!(
        fx.remote_file("dev", &receipt_path(&rev)).is_some(),
        "{outcome:?}"
    );
    assert_eq!(
        fx.remote_file("dev", "docs/sdh_skills/sdh-alpha.md")
            .as_deref(),
        Some("PROPOSED")
    );
    fx.sync_helper();
    let received = fx
        .helper_db
        .get_rule_proposal(fx.helper_repo, "sdh-alpha.helper.json")
        .unwrap()
        .unwrap();
    assert_eq!(received.resolved_action.as_deref(), Some("accept"));
    sync_once(&other_db);
    let text = other_db
        .get_template_file("_global", "skill.sdh-alpha.md.tmpl")
        .unwrap()
        .unwrap()
        .content;
    assert_eq!(
        text, "PROPOSED",
        "another contributor must adopt the new canon on their own sync"
    );
}

/// T-000264 S6: the auto-mode round trip — the machine, not a click.
/// Same fixture as the manual accept test, but the decision falls out
/// of `auto_decide_rule_proposals`: the scan must find the proposal,
/// the chain-inherited base must match the owner's canon, the receipt
/// must travel back, and the row must carry the machine's mark.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_auto_mode_proposal_is_decided_by_the_machine_and_the_receipt_reaches_the_contributor() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    propose(&fx, "FIRST DRAFT");
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    // Call the production post-pass with rendering scoped to the fixture.
    let outcome = super::super::project_sync::finish_rule_proposals(&fx.main_db, None);
    assert_eq!(outcome.accepted, 1, "{:?}", outcome.errors);
    assert_eq!(outcome.held, 0);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let rev = proposal_dev_sha(&fx.main_dir);
    let a = fx
        .main_db
        .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
        .unwrap()
        .unwrap();
    assert_eq!(a.status, "rendered", "{:?}", a);
    assert!(a.auto_decided, "the row must carry the machine's mark");
    // Canon applied from the immutable snapshot, receipt on dev —
    // the same machine the manual click would have driven.
    assert_eq!(
        fx.main_db
            .get_template_file("_global", "skill.sdh-alpha.md.tmpl")
            .unwrap()
            .unwrap()
            .content,
        "PROPOSED"
    );
    let receipt = dev_text(&fx.main_dir, &receipt_path(&rev)).expect("receipt on dev");
    let d: crate::models::RuleDecisionFile = serde_json::from_str(&receipt).unwrap();
    assert_eq!(d.action, "accept");
    assert_eq!(d.decided_rev, rev);
    // Publish + contributor resolution — the round trip completes.
    fx.sync_main();
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    sweep_rule_publications(&fx.main_db, &gb(), &repo, &fx.main_dir, "dev");
    fx.sync_helper();
    let p = fx
        .helper_db
        .get_rule_proposal(fx.helper_repo, "sdh-alpha.helper.json")
        .unwrap()
        .unwrap();
    assert_eq!(p.resolved_action.as_deref(), Some("accept"));
    assert_eq!(p.resolved_by.as_deref(), Some("owner"));
    // A second sweep is a no-op: the acceptance row exists, so the
    // proposal never re-enters the candidate set (idempotence is what
    // makes the per-pass hook safe).
    let again = super::super::project_sync::finish_rule_proposals(&fx.main_db, None);
    assert_eq!(again.accepted, 0);
    assert_eq!(again.held, 0);
    assert!(again.errors.is_empty(), "{:?}", again.errors);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_prepared_row_resumes_decided_when_the_receipt_is_already_there() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    let rev = proposal_dev_sha(&fx.main_dir);
    // Crash-sim: the receipt reached dev but the row still says
    // `prepared` — the resume must find the identical receipt and
    // continue at `decided`, never re-commit it.
    let receipt = serde_json::to_string(&crate::models::RuleDecisionFile {
        format: 1,
        action: "accept".into(),
        login: "helper".into(),
        rule: "sdh-alpha".into(),
        decided_by: "owner".into(),
        decided_at: "2026-11-08T00:00:00Z".into(),
        decided_rev: rev.clone(),
        seq: 1,
    })
    .unwrap();
    write(&fx.main_dir, &receipt_path(&rev), &receipt);
    g(&fx.main_dir, &["add", ".sdh/rule-decisions"]);
    g(&fx.main_dir, &["commit", "-q", "-m", "receipt"]);
    fx.main_db
        .insert_rule_acceptance(&crate::models::RuleAcceptance {
            repo_id: fx.main_repo,
            rule: "sdh-alpha".into(),
            proposer_login: "helper".into(),
            decided_rev: rev.clone(),
            action: "accept".into(),
            receipt_json: receipt.clone(),
            proposal_text: "PROPOSED".into(),
            status: "prepared".into(),
            pub_state: "pending".into(),
            base_canon_hash: rp::sha256_hex(b"CANON"),
            canon_hash: None,
            auto_decided: false,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .unwrap();
    let (resumed, issues) = crate::commands::rule_proposals::sweep_acceptances(
        &fx.main_db,
        &gb(),
        &fx.main_dir,
        fx.main_repo,
        "dev",
        None,
    );
    assert!(issues.is_empty(), "{:?}", issues);
    assert_eq!(resumed, 1);
    let a = fx
        .main_db
        .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
        .unwrap()
        .unwrap();
    // Identical receipt → decided → canon applied → rendered, all in
    // one resume.
    assert_eq!(a.status, "rendered", "{:?}", a);
    assert_eq!(
        fx.main_db
            .get_template_file("_global", "skill.sdh-alpha.md.tmpl")
            .unwrap()
            .unwrap()
            .content,
        "PROPOSED"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_prepared_row_expires_only_when_no_receipt_exists() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    // The proposal moved past the rev this row decided on — with no
    // receipt at its path, `prepared` expires and stays out of the
    // publication queue forever.
    let stale = "0".repeat(40);
    let receipt = serde_json::to_string(&crate::models::RuleDecisionFile {
        format: 1,
        action: "accept".into(),
        login: "helper".into(),
        rule: "sdh-alpha".into(),
        decided_by: "owner".into(),
        decided_at: "2026-11-08T00:00:00Z".into(),
        decided_rev: stale.clone(),
        seq: 1,
    })
    .unwrap();
    fx.main_db
        .insert_rule_acceptance(&crate::models::RuleAcceptance {
            repo_id: fx.main_repo,
            rule: "sdh-alpha".into(),
            proposer_login: "helper".into(),
            decided_rev: stale.clone(),
            action: "accept".into(),
            receipt_json: receipt,
            proposal_text: "PROPOSED".into(),
            status: "prepared".into(),
            pub_state: "pending".into(),
            base_canon_hash: "x".into(),
            canon_hash: None,
            auto_decided: false,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .unwrap();
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    let out = crate::commands::rule_proposals::sweep_repo_rule_channel(
        &fx.main_db,
        Some(&gb()),
        fx.main_repo,
        None,
    );
    let a = fx
        .main_db
        .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &stale)
        .unwrap()
        .unwrap();
    assert_eq!(a.status, "expired", "{:?} {:?}", a, out.issues);
    assert!(fx
        .main_db
        .list_publishable_rule_acceptances()
        .unwrap()
        .iter()
        .all(|x| x.decided_rev != stale));
    let _ = repo;
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_receipt_erased_by_a_divergence_reset_is_republished_from_the_row() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    let rev = proposal_dev_sha(&fx.main_dir);
    crate::commands::rule_proposals::decide(
        &fx.main_db,
        fx.main_repo,
        "sdh-alpha",
        "helper",
        &rev,
        "accept",
    )
    .unwrap();
    // The receipt was committed but lost to a reset — the file is gone
    // from dev while the row says decided+pending.
    let rel = receipt_path(&rev);
    g(&fx.main_dir, &["rm", "-q", &rel]);
    g(
        &fx.main_dir,
        &["commit", "-q", "-m", "reset the receipt away"],
    );
    assert!(dev_text(&fx.main_dir, &rel).is_none());
    // The publication sweep recreates the commit from `receipt_json`
    // without rolling the row back.
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    let issues = sweep_rule_publications(&fx.main_db, &gb(), &repo, &fx.main_dir, "dev");
    assert!(issues.is_empty(), "{:?}", issues);
    assert!(dev_text(&fx.main_dir, &rel).is_some());
    let a = fx
        .main_db
        .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
        .unwrap()
        .unwrap();
    assert_eq!(a.status, "rendered");
    assert_eq!(a.pub_state, "pending");
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_permanent_push_refusal_marks_the_receipt_blocked() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    let rev = proposal_dev_sha(&fx.main_dir);
    crate::commands::rule_proposals::decide(
        &fx.main_db,
        fx.main_repo,
        "sdh-alpha",
        "helper",
        &rev,
        "accept",
    )
    .unwrap();
    // A permanent refusal on refs/heads/dev — the protected-branch
    // shape — marks every pending receipt of this repo `blocked`.
    let hook = fx.origin.join("hooks/update");
    fs::write(
            &hook,
            "#!/bin/sh\nif [ \"$1\" = \"refs/heads/dev\" ]; then\n  echo \"error: GH006: Protected branch update failed for $1\" >&2\n  exit 1\nfi\nexit 0\n",
        )
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fx.sync_main();
    let a = fx
        .main_db
        .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
        .unwrap()
        .unwrap();
    assert_eq!(a.pub_state, "blocked", "{:?}", a);
    // The queue keeps it — `blocked` is retryable, not terminal.
    assert!(fx
        .main_db
        .list_publishable_rule_acceptances()
        .unwrap()
        .iter()
        .any(|x| x.decided_rev == rev));
    // The refusal lifted: the next push carries dev, the next sync's
    // origin check settles `published`.
    fs::remove_file(&hook).unwrap();
    fx.sync_main();
    fx.sync_main();
    let a = fx
        .main_db
        .get_rule_acceptance(fx.main_repo, "sdh-alpha", "helper", &rev)
        .unwrap()
        .unwrap();
    assert_eq!(a.pub_state, "published", "{:?}", a);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn disable_removes_the_catalogs_from_dev_and_cleans_the_tables() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    let rev = proposal_dev_sha(&fx.main_dir);
    crate::commands::rule_proposals::decide(
        &fx.main_db,
        fx.main_repo,
        "sdh-alpha",
        "helper",
        &rev,
        "accept",
    )
    .unwrap();
    fx.sync_main();
    assert!(dev_text(&fx.main_dir, &receipt_path(&rev)).is_some());
    assert!(!fx
        .main_db
        .list_rule_acceptances(fx.main_repo)
        .unwrap()
        .is_empty());
    disable_shared_mode(&fx.main_db, &gb(), fx.main_repo).unwrap();
    // Both catalogs left dev with the rest of `.sdh/`…
    assert_eq!(fx.remote_file("dev", &receipt_path(&rev)), None);
    assert_eq!(
        fx.remote_file("dev", ".sdh/rule-proposals/sdh-alpha.helper.json"),
        None
    );
    // …and the local state died with the share.
    assert!(fx
        .main_db
        .list_rule_acceptances(fx.main_repo)
        .unwrap()
        .is_empty());
    assert!(fx
        .main_db
        .list_rule_proposals(fx.main_repo)
        .unwrap()
        .is_empty());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_withdrawn_proposal_uploads_and_the_owner_sees_the_terminal_state() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    // The contributor withdraws — its own file, a terminal version at
    // the SAME seq.
    fx.helper_db
        .set_rule_proposal_status(fx.helper_repo, "sdh-alpha.helper.json", "withdrawn")
        .unwrap();
    fx.sync_helper();
    let remote = fx
        .remote_file("dev", ".sdh/rule-proposals/sdh-alpha.helper.json")
        .expect("the withdrawn version reached origin/dev");
    let wire: crate::models::RuleProposalFile = serde_json::from_str(&remote).unwrap();
    assert_eq!(wire.status, "withdrawn");
    assert_eq!(wire.seq, 1);
    fx.sync_main();
    let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
    let list =
        crate::commands::rule_proposals::list_owner_proposals(&fx.main_db, Some(&gb()), &repo)
            .unwrap();
    let p = list
        .iter()
        .find(|v| v.file_name == "sdh-alpha.helper.json")
        .expect("listed");
    assert_eq!(p.status, "withdrawn");
}

// ----- T-000257: detached publication provenance -------------------------

/// A repo whose `dev` carries unpushed commits while the remote tip moved
/// with foreign work — the shape that made the naive `shared_commit_on_tip`
/// delete remote-only files (the lensa inbox incident).
fn detached_fixture() -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    write(d, "README.md", "hi\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "init"]);
    dir
}

/// `dev` diverged from `tip` at `base`: `tip` then gained `remote_adds`,
/// `dev` gained `local_adds` (committed as its own tip).
fn diverge(
    d: &Path,
    remote_adds: &[(&str, &str)],
    local_adds: &[(&str, &str)],
    local_rms: &[&str],
) -> (String, String) {
    g(d, &["checkout", "-q", "-b", "tip"]);
    for (rel, content) in remote_adds {
        write(d, rel, content);
    }
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "foreign work"]);
    let remote = g(d, &["rev-parse", "tip"]);
    g(d, &["checkout", "-q", "dev"]);
    for rel in local_rms {
        g(d, &["rm", "-q", rel]);
    }
    for (rel, content) in local_adds {
        write(d, rel, content);
    }
    write(d, "src/private.rs", "fn secret() {}\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "ours"]);
    let local = g(d, &["rev-parse", "dev"]);
    (local, remote)
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn detached_publication_keeps_foreign_work_and_publishes_our_retraction() {
    let dir = detached_fixture();
    let d = dir.path();
    write(d, "docs/InOutBox/inbox/q/REQ-001_x.md", "body\n");
    write(d, "docs/InOutBox/inbox/q/REQ-001_x.response.md", "ans\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "base"]);
    let (local, remote) = diverge(
        d,
        &[("docs/InOutBox/inbox/q/REQ-002_y.md", "foreign\n")],
        &[],
        &["docs/InOutBox/inbox/q/REQ-001_x.md"],
    );
    let spec = vec!["docs/InOutBox".to_string()];
    let sha = shared_commit_on_tip(
        &gb(),
        d,
        &local,
        &remote,
        "me",
        &spec,
        &[],
        &Some(BTreeSet::new()),
        &mut Vec::new(),
    )
    .unwrap()
    .expect("the retraction must publish");
    // The foreign delivery survives — this line is the regression.
    assert_eq!(
        g(
            d,
            &["show", &format!("{sha}:docs/InOutBox/inbox/q/REQ-002_y.md")]
        ),
        "foreign"
    );
    // The response, untouched on both sides, stays.
    assert_eq!(
        g(
            d,
            &[
                "show",
                &format!("{sha}:docs/InOutBox/inbox/q/REQ-001_x.response.md")
            ]
        ),
        "ans"
    );
    // Our retraction publishes.
    assert!(g(
        d,
        &[
            "ls-tree",
            "--name-only",
            &sha,
            "--",
            "docs/InOutBox/inbox/q/REQ-001_x.md"
        ]
    )
    .is_empty());
    // The user's private commit never travels.
    assert!(g(d, &["ls-tree", "--name-only", &sha, "--", "src/private.rs"]).is_empty());
    // And the local ref is not moved — the commit stands on the remote tip.
    assert_eq!(g(d, &["rev-parse", "dev"]), local);
    assert_eq!(g(d, &["rev-parse", &format!("{sha}^")]), remote);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn detached_publication_does_not_overwrite_newer_foreign_work() {
    // The "todo ghost": our tree's stale copy must not replace the
    // remote's newer version.
    let dir = detached_fixture();
    let d = dir.path();
    write(d, "docs/todo.md", &todo(&["T-000001"]));
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "base"]);
    let (local, remote) = diverge(
        d,
        &[("docs/todo.md", &todo(&["T-000001", "T-000002"]))],
        &[],
        &[],
    );
    let spec = vec!["docs/todo.md".to_string()];
    assert_eq!(
        shared_commit_on_tip(
            &gb(),
            d,
            &local,
            &remote,
            "me",
            &spec,
            &[],
            &Some(BTreeSet::new()),
            &mut Vec::new(),
        )
        .unwrap(),
        None,
        "a stale local copy must not publish"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn detached_publication_merges_task_files_by_id() {
    let dir = detached_fixture();
    let d = dir.path();
    write(d, "docs/todo.md", &todo(&["T-000001"]));
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "base"]);
    let (local, remote) = diverge(
        d,
        &[("docs/todo.md", &todo(&["T-000001", "T-000002"]))],
        &[("docs/todo.md", &todo(&["T-000001", "T-000003"]))],
        &[],
    );
    let spec = vec!["docs/todo.md".to_string()];
    let sha = shared_commit_on_tip(
        &gb(),
        d,
        &local,
        &remote,
        "me",
        &spec,
        &[],
        &Some(BTreeSet::new()),
        &mut Vec::new(),
    )
    .unwrap()
    .expect("both sides added a row — the merge must publish");
    let merged = g(d, &["show", &format!("{sha}:docs/todo.md")]);
    for id in ["T-000001", "T-000002", "T-000003"] {
        assert!(merged.contains(id), "missing {}:\n{}", id, merged);
    }
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn detached_publication_reuses_the_existing_blob_under_clean_filters() {
    // A blob already in the object store rides through by id. Re-hashing
    // its bytes with `hash-object --path` would run the clean filters a
    // second time: CRLF bytes under a `text` attribute lose the CR, and
    // UTF-8 bytes under `working-tree-encoding=UTF-16` are decoded as
    // UTF-16 — both produce a DIFFERENT object.
    let dir = detached_fixture();
    let d = dir.path();
    write(d, "docs/base.md", "base\n");
    // The attributes are committed first so the blobs below are stored
    // THROUGH the clean filters — their object ids are the filtered
    // form — and so the worktree still carries them when the detached
    // publication runs.
    write(
        d,
        ".gitattributes",
        "*.raw text\n*.enc working-tree-encoding=UTF-16\n",
    );
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "base"]);
    g(d, &["checkout", "-q", "-b", "tip"]);
    write(d, "docs/InOutBox/inbox/q/REQ-002_y.md", "foreign\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "foreign work"]);
    let remote = g(d, &["rev-parse", "tip"]);
    g(d, &["checkout", "-q", "dev"]);
    // Our side carries raw-CRLF and UTF-8-stored blobs the remote fork
    // never had: they publish, and a naive publisher would re-filter them.
    write(d, "docs/x.raw", "a\r\nb\r\n");
    // `working-tree-encoding=UTF-16` requires a BOM in the worktree file —
    // real UTF-16LE bytes, not a string written as UTF-8.
    let enc: Vec<u8> = [0xFFu8, 0xFE]
        .into_iter()
        .chain(
            "encoded payload\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        )
        .collect();
    std::fs::write(d.join("docs/y.enc"), enc).unwrap();
    write(d, "src/private.rs", "fn secret() {}\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "private"]);
    let local = g(d, &["rev-parse", "dev"]);
    let raw_blob = g(d, &["rev-parse", "dev:docs/x.raw"]);
    let enc_blob = g(d, &["rev-parse", "dev:docs/y.enc"]);

    let spec = vec!["docs".to_string()];
    let sha = shared_commit_on_tip(
        &gb(),
        d,
        &local,
        &remote,
        "me",
        &spec,
        &[],
        &Some(BTreeSet::new()),
        &mut Vec::new(),
    )
    .unwrap()
    .expect("the new blobs must publish");
    assert_eq!(
        g(d, &["rev-parse", &format!("{sha}:docs/x.raw")]),
        raw_blob,
        "a CRLF blob must keep its id, not be re-cleaned"
    );
    assert_eq!(
        g(d, &["rev-parse", &format!("{sha}:docs/y.enc")]),
        enc_blob,
        "an already-clean blob must keep its id under working-tree-encoding"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn detached_publication_lets_a_remote_re_add_after_a_common_delete_live() {
    // The file was deleted BEFORE the histories forked, then the remote
    // side re-added the same bytes. A historical lookup that ignores the
    // merge base reads that as "we deleted it" and publishes a delete —
    // the exact A/D oscillation T-000257 exists to kill.
    let dir = detached_fixture();
    let d = dir.path();
    write(d, "docs/shared.md", "shared bytes\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "shared file"]);
    g(d, &["rm", "-q", "docs/shared.md"]);
    g(d, &["commit", "-q", "-m", "common deletion"]);
    let (local, remote) = diverge(
        d,
        &[("docs/shared.md", "shared bytes\n")], // remote re-adds the same bytes
        &[],
        &[],
    );
    let spec = vec!["docs".to_string()];
    let published = shared_commit_on_tip(
        &gb(),
        d,
        &local,
        &remote,
        "me",
        &spec,
        &[],
        &Some(BTreeSet::new()),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(
        published, None,
        "a remote re-add after a common deletion is foreign work, not our retraction"
    );
    // The re-added bytes really are the historically deleted ones — the
    // case the old historical-fallback read as our retraction.
    assert_eq!(
        g(d, &["rev-parse", "tip:docs/shared.md"]),
        g(d, &["rev-parse", "dev~2:docs/shared.md"]),
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn detached_publication_repairs_sole_writer_drift_with_unchanged_canon() {
    // The branch rewrote a file only this repo authors (a skill's canon
    // text — the shape a released proposal leaves behind). Ours equals
    // the merge base, so the stale-side shortcut must not let the drift
    // stand: sole-writer paths publish canon regardless (T-000257).
    let dir = detached_fixture();
    let d = dir.path();
    write(d, "docs/sdh_skills/some-rule.md", "canon\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "canon"]);
    let (local, remote) = diverge(
        d,
        &[("docs/sdh_skills/some-rule.md", "rewritten on the branch\n")],
        &[],
        &[],
    );
    let spec = vec!["docs".to_string()];
    let sha = shared_commit_on_tip(
        &gb(),
        d,
        &local,
        &remote,
        "me",
        &spec,
        &[],
        &Some(BTreeSet::new()),
        &mut Vec::new(),
    )
    .unwrap()
    .expect("canon must republish over sole-writer drift");
    assert_eq!(
        g(
            d,
            &["rev-parse", &format!("{sha}:docs/sdh_skills/some-rule.md")]
        ),
        g(d, &["rev-parse", "dev:docs/sdh_skills/some-rule.md"]),
        "the branch gets the canon blob back"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn detached_publication_preserves_the_source_entry_mode() {
    // A blob rides through by id; its tree entry mode rides too — an
    // executable must not come out the other side as `100644`, nor a
    // symlink as a plain file holding the target text (T-000257).
    let dir = detached_fixture();
    let d = dir.path();
    write(d, "docs/base.md", "base\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "base"]);
    let (_, remote) = diverge(d, &[("docs/foreign.md", "foreign\n")], &[], &[]);
    write(d, "docs/tool.sh", "#!/bin/sh\nexit 0\n");
    g(d, &["add", "docs/tool.sh"]);
    g(d, &["update-index", "--chmod=+x", "docs/tool.sh"]);
    let blob = g(d, &["hash-object", "-w", "docs/tool.sh"]);
    g(
        d,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{},docs/link.sh", blob),
        ],
    );
    g(d, &["commit", "-q", "-m", "exec + symlink"]);
    let local = g(d, &["rev-parse", "dev"]);
    let spec = vec!["docs".to_string()];
    let sha = shared_commit_on_tip(
        &gb(),
        d,
        &local,
        &remote,
        "me",
        &spec,
        &[],
        &Some(BTreeSet::new()),
        &mut Vec::new(),
    )
    .unwrap()
    .expect("the exec and symlink entries must publish");
    let tree = g(
        d,
        &[
            "ls-tree",
            sha.as_str(),
            "--",
            "docs/tool.sh",
            "docs/link.sh",
        ],
    );
    assert!(tree.contains("100755"), "executable mode rides: {tree}");
    assert!(tree.contains("120000"), "symlink mode rides: {tree}");
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn detached_publication_leaves_paths_outside_the_spec_alone() {
    // `.sdh/rule-proposals/` has its own transport; `.github/` is the
    // user's — neither is the shared spec's business.
    let dir = detached_fixture();
    let d = dir.path();
    write(d, ".github/workflows/ci.yml", "on: push\n");
    write(d, "docs/todo.md", &todo(&["T-000001"]));
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "base"]);
    let (local, remote) = diverge(
        d,
        &[
            (".sdh/rule-proposals/sdh-alpha.helper.json", "{}\n"),
            ("docs/todo.md", &todo(&["T-000001", "T-000002"])),
        ],
        &[],
        &[],
    );
    let spec = vec!["docs/todo.md".to_string()];
    let res = shared_commit_on_tip(
        &gb(),
        d,
        &local,
        &remote,
        "me",
        &spec,
        &[],
        &Some(BTreeSet::new()),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(res, None, "nothing in scope differs");
    // And the out-of-scope file on the remote is untouched either way.
    assert_eq!(
        g(
            d,
            &["show", "tip:.sdh/rule-proposals/sdh-alpha.helper.json"]
        ),
        "{}"
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_held_skill_path_is_never_written_to_the_proposers_branch() {
    // The proposer's own branch keeps the proposed text while the
    // proposal is unresolved — `sole_writer` must not clobber it. The
    // sibling file is the control: it still gets the canon.
    let dir = detached_fixture();
    let d = dir.path();
    write(d, "docs/sdh_skills/sdh-alpha.md", "CANON\n");
    write(d, "docs/sdh_skills/sdh-beta.md", "CANON\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "canon"]);
    g(d, &["checkout", "-q", "-b", "helper-dev"]);
    write(d, "docs/sdh_skills/sdh-alpha.md", "PROPOSED\n");
    write(d, "docs/sdh_skills/sdh-beta.md", "PROPOSED\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "the proposal texts"]);
    g(d, &["checkout", "-q", "dev"]);
    write(d, "docs/sdh_skills/sdh-alpha.md", "CANON2\n");
    write(d, "docs/sdh_skills/sdh-beta.md", "CANON2\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "newer canon"]);
    let spec = vec!["docs/sdh_skills".to_string()];
    let held = BTreeSet::from(["docs/sdh_skills/sdh-alpha.md".to_string()]);
    plumb_into_branch(
        &gb(),
        d,
        "helper-dev",
        &spec,
        "me",
        &[],
        &Some(held),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(
        g(d, &["show", "helper-dev:docs/sdh_skills/sdh-alpha.md"]),
        "PROPOSED",
        "the held skill keeps the proposed text"
    );
    assert_eq!(
        g(d, &["show", "helper-dev:docs/sdh_skills/sdh-beta.md"]),
        "CANON2",
        "an un-held skill takes the canon as before"
    );
}

// ----- T-000257: pending skill holds ------------------------------------

/// A single-branch repo plus a db knowing `sdh-alpha` — the fixture for
/// `pending_skill_holds`, which reads the proposal catalogs OFF dev.
fn proposal_repo() -> (tempfile::TempDir, AppDb) {
    let dir = tempfile::TempDir::new().unwrap();
    let d = dir.path();
    g(d, &["init", "-q"]);
    g(d, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    configure(d);
    write(d, "README.md", "x\n");
    g(d, &["add", "."]);
    g(d, &["commit", "-q", "-m", "init"]);
    let db = AppDb::new(dir.path().join("test.db")).unwrap();
    db.upsert_template_file("_global", "skill.sdh-alpha.md.tmpl", "CANON", false)
        .unwrap();
    (dir, db)
}

fn proposal_json(login: &str, rule: &str, status: &str) -> String {
    serde_json::json!({
        "format": 1u32, "login": login, "rule": rule, "text": "PROPOSED",
        "at": "2026-11-18T00:00:00Z", "seq": 1, "status": status,
    })
    .to_string()
}

fn commit_proposal(d: &Path, file_name: &str, json: &str) -> String {
    write(d, &format!(".sdh/rule-proposals/{file_name}"), json);
    g(d, &["add", ".sdh"]);
    g(d, &["commit", "-q", "-m", "proposal"]);
    g(
        d,
        &["rev-parse", &format!("dev:.sdh/rule-proposals/{file_name}")],
    )
}

/// Snapshot + held-set in one call: the shape the old `pending_skill_holds`
/// had before the catalogs were hoisted to one read per pass.
fn holds(db: &AppDb, d: &Path, dev: &str, login: &str) -> BTreeSet<String> {
    load_proposal_snapshot(db, &gb(), d, dev)
        .map(|s| held_skills_for(&s, login))
        .expect("catalogs read")
}

const HELD: &str = "docs/sdh_skills/sdh-alpha.md";

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn catalog_batch_keeps_the_next_chunk_and_reports_bad_neighbors() {
    let (dir, _db) = proposal_repo();
    let d = dir.path();
    for i in 0..40 {
        let login = format!("helper{i}");
        write(
            d,
            &format!(".sdh/rule-proposals/sdh-alpha.{login}.json"),
            &proposal_json(&login, "sdh-alpha", "open"),
        );
    }
    write(d, ".sdh/rule-proposals/sdh-alpha.bad.json", "invalid");
    write(
        d,
        ".sdh/rule-proposals/sdh-alpha.big.json",
        &"x".repeat(rp::MAX_ARTIFACT_BYTES as usize + 1),
    );
    g(d, &["add", ".sdh"]);
    g(d, &["commit", "-qm", "catalog"]);
    g(d, &["update-ref", "refs/remotes/origin/dev", "HEAD"]);
    let mut issues = Vec::new();
    let cats = proposal_catalogs(
        &gb(),
        d,
        "dev",
        &|rule| rule == "sdh-alpha",
        &mut issues,
        true,
    );
    assert_eq!(cats.local.0.len(), 40);
    assert_eq!(cats.origin.0, cats.local.0);
    assert_eq!(issues.len(), 2, "{issues:?}");
    assert!(issues
        .iter()
        .any(|e| e.contains("bad.json") && e.contains("invalid JSON")));
    assert!(issues
        .iter()
        .any(|e| e.contains("big.json") && e.contains("too large")));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn an_open_proposal_holds_its_skill_on_the_proposers_branch() {
    let (dir, db) = proposal_repo();
    commit_proposal(
        dir.path(),
        "sdh-alpha.helper.json",
        &proposal_json("helper", "sdh-alpha", "open"),
    );
    let held = holds(&db, dir.path(), "dev", "helper");
    assert_eq!(held, BTreeSet::from([HELD.to_string()]));
    // Another login's branch is not the proposer's.
    let other = holds(&db, dir.path(), "dev", "someone");
    assert!(other.is_empty());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_decided_proposal_releases_the_hold() {
    let (dir, db) = proposal_repo();
    let d = dir.path();
    let sha = commit_proposal(
        d,
        "sdh-alpha.helper.json",
        &proposal_json("helper", "sdh-alpha", "open"),
    );
    let receipt = serde_json::json!({
        "format": 1u32, "action": "accept", "login": "helper",
        "rule": "sdh-alpha", "decided_by": "Owner",
        "decided_at": "2026-11-18T01:00:00Z", "decided_rev": sha, "seq": 1,
    })
    .to_string();
    write(
        d,
        &format!(".sdh/rule-decisions/sdh-alpha.helper.{sha}.json"),
        &receipt,
    );
    g(d, &["add", ".sdh"]);
    g(d, &["commit", "-q", "-m", "decision"]);
    let held = holds(&db, d, "dev", "helper");
    assert!(
        held.is_empty(),
        "the receipt releases the skill: {:?}",
        held
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_withdrawn_proposal_holds_nothing() {
    let (dir, db) = proposal_repo();
    commit_proposal(
        dir.path(),
        "sdh-alpha.helper.json",
        &proposal_json("helper", "sdh-alpha", "withdrawn"),
    );
    let held = holds(&db, dir.path(), "dev", "helper");
    assert!(held.is_empty());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_malformed_proposal_still_holds_its_skill_by_name() {
    let (dir, db) = proposal_repo();
    // Garbage the catalog reader cannot parse: the name is enough to hold.
    commit_proposal(dir.path(), "sdh-alpha.helper.json", "not json {{{");
    let held = holds(&db, dir.path(), "dev", "helper");
    assert_eq!(held, BTreeSet::from([HELD.to_string()]));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_proposal_on_origin_dev_alone_still_holds() {
    // The local dev lags `origin/dev`: the proposal exists only on the
    // fetched snapshot and must still hold the skill.
    let (dir, db) = proposal_repo();
    let d = dir.path();
    commit_proposal(
        d,
        "sdh-alpha.helper.json",
        &proposal_json("helper", "sdh-alpha", "open"),
    );
    let tip = g(d, &["rev-parse", "dev"]);
    g(d, &["update-ref", "refs/remotes/origin/dev", &tip]);
    g(d, &["reset", "-q", "--hard", "dev~1"]);
    assert!(g(d, &["ls-tree", "--name-only", "dev", "--", ".sdh"]).is_empty());
    let held = holds(&db, d, "dev", "helper");
    assert_eq!(held, BTreeSet::from([HELD.to_string()]));
}

// ----- T-000261: the union catalog view ---------------------------------

fn prop(seq: i64, status: &str, text: &str) -> RuleProposalFile {
    RuleProposalFile {
        format: crate::models::PROPOSAL_FORMAT,
        login: "helper".into(),
        rule: "sdh-alpha".into(),
        text: text.into(),
        at: "2026-11-18T00:00:00Z".into(),
        seq,
        status: status.into(),
        base_canon_hash: None,
    }
}

fn dec(rev: &str) -> crate::models::RuleDecisionFile {
    crate::models::RuleDecisionFile {
        format: 1,
        action: "accept".into(),
        login: "helper".into(),
        rule: "sdh-alpha".into(),
        decided_by: "owner".into(),
        decided_at: "2026-11-18T01:00:00Z".into(),
        decided_rev: rev.into(),
        seq: 1,
    }
}

const PNAME: &str = "sdh-alpha.helper.json";
const PPATH: &str = ".sdh/rule-proposals/sdh-alpha.helper.json";

#[test]
fn union_proposals_fold_by_the_effective_version_not_the_read_order() {
    // Greater seq wins, whichever rev the fold saw first.
    let older: ProposalMap = BTreeMap::from([(
        PNAME.to_string(),
        ("s1".to_string(), prop(1, "open", "OLD")),
    )]);
    let newer: ProposalMap = BTreeMap::from([(
        PNAME.to_string(),
        ("s2".to_string(), prop(2, "open", "NEW")),
    )]);
    for maps in [vec![&older, &newer], vec![&newer, &older]] {
        let u = union_proposals(maps);
        let u = &u[PNAME];
        assert_eq!(u.proposal.seq, 2);
        assert_eq!(u.proposal.text, "NEW");
        assert_eq!(u.effective_shas, BTreeSet::from(["s2".to_string()]));
        assert_eq!(
            u.seen_shas,
            BTreeSet::from(["s1".to_string(), "s2".to_string()])
        );
    }
    // Equal seq: the terminal status dominates.
    let open: ProposalMap =
        BTreeMap::from([(PNAME.to_string(), ("s1".to_string(), prop(1, "open", "X")))]);
    let gone: ProposalMap = BTreeMap::from([(
        PNAME.to_string(),
        ("s9".to_string(), prop(1, "withdrawn", "X")),
    )]);
    let u = union_proposals([&open, &gone]);
    assert_eq!(u[PNAME].proposal.status, "withdrawn");
    // Canonically equal content under different blob shas: one version,
    // both aliases resolve (D7 — the CAS accepts either name).
    let a: ProposalMap = BTreeMap::from([(
        PNAME.to_string(),
        ("shaA".to_string(), prop(1, "open", "X")),
    )]);
    let b: ProposalMap = BTreeMap::from([(
        PNAME.to_string(),
        ("shaB".to_string(), prop(1, "open", "X")),
    )]);
    let u = union_proposals([&a, &b]);
    assert_eq!(
        u[PNAME].effective_shas,
        BTreeSet::from(["shaA".to_string(), "shaB".to_string()])
    );
}

#[test]
fn union_decisions_dedup_identical_receipts_and_fail_closed_on_conflicts() {
    // Same name + same sha on both refs: one entry, no conflict.
    let a: DecisionMap = BTreeMap::from([("d.json".to_string(), ("s1".to_string(), dec("rev")))]);
    let b = a.clone();
    let u = union_decisions([&a, &b]);
    assert_eq!(u.entries.len(), 1);
    assert!(u.conflicts.is_empty());
    // Same name, different bytes → out of `entries`, into `conflicts`.
    let c: DecisionMap = BTreeMap::from([("d.json".to_string(), ("s2".to_string(), dec("rev")))]);
    let u = union_decisions([&a, &c]);
    assert!(u.entries.is_empty());
    assert_eq!(
        u.conflicts["d.json"],
        BTreeSet::from(["s1".to_string(), "s2".to_string()])
    );
}

/// A snapshot built by hand — the (names, proposals) pairs per rev the
/// loader would have produced, folded the way it folds them.
fn snap(
    revs: Vec<(BTreeMap<String, String>, ProposalMap)>,
    decision_maps: Vec<DecisionMap>,
) -> ProposalSnapshot {
    let proposals = union_proposals(revs.iter().map(|(_, p)| p));
    let decisions = union_decisions(decision_maps.iter());
    ProposalSnapshot {
        revs,
        proposals,
        decisions,
    }
}

fn names() -> BTreeMap<String, String> {
    BTreeMap::from([(PPATH.to_string(), "x".to_string())])
}

#[test]
fn a_hold_follows_the_effective_version_across_refs() {
    // The stale local rev carries the open seq 1; the origin rev moved
    // to seq 2 AND its receipt arrived. The effective version resolved —
    // the hold releases, even though the visible stale revision never
    // got a receipt of its own (D7b).
    let local: ProposalMap = BTreeMap::from([(
        PNAME.to_string(),
        ("s1".to_string(), prop(1, "open", "OLD")),
    )]);
    let origin: ProposalMap = BTreeMap::from([(
        PNAME.to_string(),
        ("s2".to_string(), prop(2, "open", "NEW")),
    )]);
    let receipts: DecisionMap =
        BTreeMap::from([("r.json".to_string(), ("rs".to_string(), dec("s2")))]);
    let s = snap(
        vec![(names(), local.clone()), (names(), origin)],
        vec![BTreeMap::new(), receipts],
    );
    assert!(held_skills_for(&s, "helper").is_empty());
    // The control: a receipt that names only the STALE revision never
    // resolves the effective one — the skill stays held.
    let origin2: ProposalMap = BTreeMap::from([(
        PNAME.to_string(),
        ("s2".to_string(), prop(2, "open", "NEW")),
    )]);
    let stale_receipt: DecisionMap =
        BTreeMap::from([("r.json".to_string(), ("rs".to_string(), dec("s1")))]);
    let s = snap(
        vec![(names(), local), (names(), origin2)],
        vec![BTreeMap::new(), stale_receipt],
    );
    assert_eq!(
        held_skills_for(&s, "helper"),
        BTreeSet::from([HELD.to_string()])
    );
}

/// T-000261/D9: a local dev that lacks the fetched origin tip is stale
/// or diverged — the proposal channel never forks it: `commit_to_dev`
/// writes nothing, the branch tip does not move. Checked out here or
/// not, the gate is the same.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_diverged_local_dev_never_takes_a_proposal_channel_write() {
    let (dir, db) = proposal_repo();
    let d = dir.path();
    // `origin/dev` one commit ahead, then a foreign commit on the local
    // tip — a real divergence, dev checked out in this very worktree.
    let before = g(d, &["rev-parse", "dev"]);
    g(d, &["commit", "-q", "--allow-empty", "-m", "origin-only"]);
    let otip = g(d, &["rev-parse", "dev"]);
    g(d, &["update-ref", "refs/remotes/origin/dev", &otip]);
    g(d, &["reset", "-q", "--hard", &before]);
    g(d, &["commit", "-q", "--allow-empty", "-m", "foreign"]);
    let diverged_tip = g(d, &["rev-parse", "dev"]);
    assert!(matches!(
        dev_write_tip(&gb(), d, "dev").unwrap(),
        DevWriteTip::Blocked
    ));
    let repo = db
        .upsert_repository("o/r", None, None, None, None, None)
        .unwrap();
    let mut pass = new_pass(&repo, d, "helper");
    let change = FileChange {
        rel_path: PathBuf::from(format!("{}/x.json", rp::RULE_PROPOSALS_REL_DIR)),
        content: Some(FileContent::Bytes(b"{}".to_vec())),
    };
    commit_to_dev(&gb(), &mut pass, "dev", &[change], "subject");
    assert_eq!(
        g(d, &["rev-parse", "dev"]),
        diverged_tip,
        "the diverged dev was not forked"
    );
    assert!(!pass.committed);
    assert!(pass
        .notes
        .iter()
        .any(|n| n.status == SharedStatus::Blocked && n.detail.contains("origin tip")));
}

/// T-000261/D9: no local dev ref but the origin tip resolves — the
/// write's base is the origin tip and the branch is created at
/// `origin + the commit`: it contains the fetched truth by construction.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_missing_local_dev_is_created_at_the_origin_tip_for_a_write() {
    let (dir, db) = proposal_repo();
    let d = dir.path();
    g(d, &["commit", "-q", "--allow-empty", "-m", "origin-only"]);
    let otip = g(d, &["rev-parse", "dev"]);
    g(d, &["update-ref", "refs/remotes/origin/dev", &otip]);
    g(d, &["checkout", "-q", "-b", "other"]);
    g(d, &["update-ref", "-d", "refs/heads/dev"]);
    assert!(matches!(
        dev_write_tip(&gb(), d, "dev").unwrap(),
        DevWriteTip::CreateAtOrigin(_)
    ));
    let repo = db
        .upsert_repository("o/r", None, None, None, None, None)
        .unwrap();
    let mut pass = new_pass(&repo, d, "helper");
    let change = FileChange {
        rel_path: PathBuf::from(format!("{}/x.json", rp::RULE_PROPOSALS_REL_DIR)),
        content: Some(FileContent::Bytes(b"{}".to_vec())),
    };
    commit_to_dev(&gb(), &mut pass, "dev", &[change], "subject");
    assert!(pass.committed);
    let tip = g(d, &["rev-parse", "dev"]);
    assert_eq!(
        g(d, &["rev-parse", &format!("{}^", tip)]),
        otip,
        "the new branch sits on the fetched tip"
    );
    assert_eq!(
        g(
            d,
            &[
                "show",
                &format!("dev:{}/x.json", rp::RULE_PROPOSALS_REL_DIR)
            ]
        ),
        "{}"
    );
}

/// T-000261, the reported bug end to end: the owner's receipt rides
/// `origin/dev`; the contributor's LOCAL dev is diverged and cannot
/// fast-forward. The union read still resolves the proposal — the old
/// single-ref read never saw the receipt until a manual git repair.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_receipt_on_origin_alone_still_resolves_on_a_diverged_local_dev() {
    let fx = two_installs();
    fx.make_participant();
    seed_rule(&fx.main_db);
    seed_rule(&fx.helper_db);
    propose(&fx, "PROPOSED");
    fx.sync_helper();
    fx.sync_main();
    let rev = proposal_dev_sha(&fx.main_dir);
    crate::commands::rule_proposals::decide(
        &fx.main_db,
        fx.main_repo,
        "sdh-alpha",
        "helper",
        &rev,
        "accept",
    )
    .unwrap();
    fx.sync_main(); // the receipt pushes to origin/dev
                    // The helper's local dev carries a foreign commit — it cannot ff,
                    // so the ref goes stale and the merge side reports the divergence.
    g(&fx.helper_dir, &["checkout", "-q", "dev"]);
    write(&fx.helper_dir, "foreign.txt", "x");
    g(&fx.helper_dir, &["add", "foreign.txt"]);
    g(&fx.helper_dir, &["commit", "-q", "-m", "foreign"]);
    let stale_tip = g(&fx.helper_dir, &["rev-parse", "dev"]);
    g(&fx.helper_dir, &["checkout", "-q", "helper-dev"]);
    fx.sync_helper();
    let p = fx
        .helper_db
        .get_rule_proposal(fx.helper_repo, PNAME)
        .unwrap()
        .unwrap();
    assert_eq!(
        p.resolved_action.as_deref(),
        Some("accept"),
        "the union read resolved the receipt: {:?}",
        p
    );
    assert_eq!(
        g(&fx.helper_dir, &["rev-parse", "dev"]),
        stale_tip,
        "the diverged local dev was not forked or reset by the channel"
    );
}
