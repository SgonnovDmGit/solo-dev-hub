use super::*;
use crate::sync::topology::privacy::Account;
use std::{collections::BTreeMap, path::PathBuf};
use tempfile::TempDir;

const SENDER: &str = "owner/server";
const RECIPIENT: &str = "another/server"; // Same basename, different full identities.

fn discovery() -> Discovery {
    let project_uuid = uuid::Uuid::new_v4();
    let route = Route {
        sender: SENDER.into(),
        recipient: RECIPIENT.into(),
    };
    Discovery::from_anchor(
        VerifiedAnchor {
            identity: Identity {
                owner: "owner".into(),
                pointer: super::super::Pointer {
                    format: 1,
                    project_uuid,
                    anchor: SENDER.into(),
                    dev_ref: "dev".into(),
                },
            },
            payload: super::super::Payload {
                format: 1,
                project_uuid,
                name: "not-for-the-wire".into(),
                project_type: "standard".into(),
                parts: Vec::new(),
                routes: vec![route.clone()],
                connections: Vec::new(),
                handover: None,
            },
            revision: "pinned-fixture-anchor".into(),
        },
        &route,
    )
    .unwrap()
}

fn git() -> GitBinary {
    GitBinary::new(PathBuf::from("git"))
}

fn g(path: &Path, args: &[&str]) -> String {
    let out = git_sync::run_ok(&git(), path, args).unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn api_facts(login: &str, ids: [i64; 2], audience: Audience) -> Evidence {
    let visibility = match audience {
        Audience::Private => Visibility::Private,
        Audience::ApprovedPublic => Visibility::Public,
    };
    Evidence {
        account: Some(Account {
            login: login.into(),
            id: 41,
        }),
        repos: [SENDER, RECIPIENT]
            .into_iter()
            .zip(ids)
            .map(|(repo, github_id)| RepoFact {
                full_name: repo.into(),
                github_id,
                visibility,
                can_administer: repo.split_once('/').unwrap().0 == login,
            })
            .collect(),
        approve_private_anchor: false,
    }
}

fn evidence(login: &str, ids: [i64; 2], audience: Audience) -> EndpointEvidence {
    EndpointEvidence::from_authenticated(&api_facts(login, ids, audience), Instant::now()).unwrap()
}

/// The fixture attestation token for one uniform visibility posture. Both
/// writers of a fixture share the posture, so a valid handshake needs the
/// same token on both lanes; a renewal into a different audience attests a
/// different token and must not complete against the pre-drift lane.
fn attestation_for(audience: Audience) -> Revision {
    Revision::of(format!("fixture-visibility:{audience:?}").as_bytes())
}

pub(super) struct Fixture {
    git: GitBinary,
    origin: [TempDir; 2],
    discovery: Discovery,
    writers: [LocalWriter; 2],
    facts: [EndpointEvidence; 2],
    approvals: [Approval; 2],
    attestation: Revision,
}

impl Fixture {
    pub(super) fn new(audience: Audience) -> Self {
        let origin = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        for remote in &origin {
            g(remote.path(), &["init", "--bare", "-b", "dev"]);
            let tree = g(remote.path(), &["write-tree"]);
            let source = g(
                remote.path(),
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit-tree",
                    &tree,
                    "-m",
                    "unrelated source",
                ],
            );
            for branch in ["refs/heads/dev", "refs/heads/main"] {
                g(remote.path(), &["update-ref", branch, &source]);
            }
        }
        let discovery = discovery();
        let writers =
            [(SENDER, "owner", 7), (RECIPIENT, "another", 8)].map(|(repo, login, github_id)| {
                LocalWriter {
                    repo: repo.into(),
                    login: login.into(),
                    github_id,
                    checked: Instant::now(),
                }
            });
        let facts = writers
            .each_ref()
            .map(|writer| evidence(&writer.login, [7, 8], audience));
        let approvals = [Side::Sender, Side::Recipient].map(|side| {
            let i = index(side);
            Approval::approve_metadata(&discovery, &writers[i], &facts[i], side, audience).unwrap()
        });
        Self {
            git: git(),
            origin,
            discovery,
            writers,
            facts,
            approvals,
            attestation: attestation_for(audience),
        }
    }

    fn storage(&self, side: Side) -> ExchangeStorage<'_> {
        let i = index(side);
        ExchangeStorage::new(
            &self.git,
            &self.discovery,
            &self.writers[i],
            &self.facts[i],
            &self.approvals[i],
            self.attestation.clone(),
        )
        .unwrap()
        .fixture_urls(self.origin[0].path(), self.origin[1].path())
    }

    pub(super) fn revocation_storage(&self, deadline: Instant) -> ExchangeStorage<'_> {
        ExchangeStorage::for_revocation(
            &self.git,
            &self.writers[0],
            &self.approvals[0],
            self.attestation.clone(),
            deadline,
        )
        .unwrap()
        .fixture_urls(self.origin[0].path(), self.origin[1].path())
    }

    fn binding(&self) -> &Binding {
        self.approvals[0].binding()
    }

    fn publish(&self, side: Side, action: Action<'_>) -> Result<Outcome> {
        self.storage(side).snapshot()?.publish(action)
    }

    fn recorded(&self, side: Side, name: &ReqName) -> Progress {
        self.storage(side)
            .snapshot()
            .unwrap()
            .progress(name)
            .unwrap()
    }

    fn establish(&self) {
        assert_eq!(
            self.publish(Side::Sender, Action::Offer),
            Ok(Outcome::Published)
        );
        assert_eq!(
            self.publish(Side::Recipient, Action::Acknowledge),
            Ok(Outcome::Published)
        );
    }
}

fn index(side: Side) -> usize {
    if side == Side::Sender {
        0
    } else {
        1
    }
}

fn send<'a>(
    name: &'a ReqName,
    expected_active: Option<&'a Revision>,
    markdown: &'a str,
) -> Action<'a> {
    Action::Send {
        name,
        expected_active,
        markdown,
        disclosure: Disclosure::Private,
    }
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn reused_recipient_slug_cannot_adopt_old_exchange() {
    let mut x = Fixture::new(Audience::Private);
    let name = ReqName::new("REQ-072.md").unwrap();
    x.establish();
    x.publish(
        Side::Sender,
        send(&name, None, "for the original repository"),
    )
    .unwrap();
    assert_eq!(
        x.recorded(Side::Recipient, &name).open.unwrap().markdown,
        "for the original repository"
    );
    let heads = x
        .origin
        .each_ref()
        .map(|repo| g(repo.path(), &["rev-parse", REF]));
    let mut checkpoint = Checkpoint::new(x.binding(), &name);
    let replacement_facts = x
        .writers
        .each_ref()
        .map(|writer| evidence(&writer.login, [7, 108], Audience::Private));
    // Keep the address and old Git objects (e.g. a mirrored fork) but replace
    // the repository identity reported out of band for that address.
    assert!(
        Approval::approve_metadata(
            &x.discovery,
            &x.writers[1],
            &replacement_facts[1],
            Side::Recipient,
            Audience::Private,
        )
        .is_err(),
        "the local registration still identifies the old recipient"
    );
    x.writers[1].github_id = 108;
    let replacement = x.discovery.bind(&replacement_facts[0]).unwrap();
    assert_eq!(x.binding().key().unwrap(), replacement.key().unwrap());
    assert_eq!(x.binding().writer_id(Side::Recipient), 8);
    assert_eq!(replacement.writer_id(Side::Recipient), 108);
    for side in [Side::Sender, Side::Recipient] {
        let i = index(side);
        assert!(
            ExchangeStorage::new(
                &x.git,
                &x.discovery,
                &x.writers[i],
                &replacement_facts[i],
                &x.approvals[i],
                x.attestation.clone(),
            )
            .is_err(),
            "the old approval cannot open a session with the replacement ({side:?})"
        );

        let new_approval = Approval::approve_metadata(
            &x.discovery,
            &x.writers[i],
            &replacement_facts[i],
            side,
            Audience::Private,
        )
        .unwrap();
        let storage = ExchangeStorage::new(
            &x.git,
            &x.discovery,
            &x.writers[i],
            &replacement_facts[i],
            &new_approval,
            x.attestation.clone(),
        )
        .unwrap()
        .fixture_urls(x.origin[0].path(), x.origin[1].path());
        let result = storage.snapshot().and_then(|session| {
            session.publish(match side {
                Side::Sender => send(&name, None, "not for the replacement"),
                Side::Recipient => Action::Acknowledge,
            })
        });
        assert_eq!(
            result,
            Err(Error::Invalid(
                "REQ wire does not match the exact canonical binding and writer"
            ))
        );
    }
    let empty = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    for remote in &empty {
        g(remote.path(), &["init", "--bare"]);
    }
    let replace_approval = Approval::approve_metadata(
        &x.discovery,
        &x.writers[0],
        &replacement_facts[0],
        Side::Sender,
        Audience::Private,
    )
    .unwrap();
    assert_eq!(replace_approval.binding(), &replacement);
    let new_storage = ExchangeStorage::new(
        &x.git,
        &x.discovery,
        &x.writers[0],
        &replacement_facts[0],
        &replace_approval,
        x.attestation.clone(),
    )
    .unwrap()
    .fixture_urls(empty[0].path(), empty[1].path());
    assert!(new_storage
        .snapshot()
        .unwrap()
        .settle(&mut checkpoint, 0)
        .is_err());
    assert_eq!(checkpoint.generation(), 0);
    assert_eq!(
        x.origin
            .each_ref()
            .map(|repo| g(repo.path(), &["rev-parse", REF])),
        heads
    );
}

#[test]
fn endpoint_evidence_requires_fresh_authenticated_exact_distinct_repository_ids() {
    use std::time::Duration;

    let discovery = discovery();
    let original = api_facts("owner", [7, 8], Audience::Private);
    let checked = Instant::now();
    let mut reversed = original.clone();
    reversed.repos.reverse();
    let bind = |facts: &Evidence| {
        EndpointEvidence::from_authenticated(facts, checked)
            .and_then(|proof| discovery.bind(&proof))
    };
    let binding = bind(&original).unwrap();
    assert_eq!(binding, bind(&reversed).unwrap());
    assert_eq!(binding.writer_id(Side::Sender), 7);
    let mut missing = original.clone();
    missing.repos.pop();
    assert!(bind(&missing).is_err());
    let mut anonymous = original.clone();
    anonymous.account = None;
    assert!(bind(&anonymous).is_err());
    let mut alias = original.clone();
    alias.repos[1].full_name = "different/server".into();
    assert!(bind(&alias).is_err());
    let mut duplicate_id = original.clone();
    duplicate_id.repos[1].github_id = 7;
    assert!(bind(&duplicate_id).is_err());
    assert!(EndpointEvidence::from_authenticated(
        &original,
        checked - Duration::from_secs(FRESH_SECONDS)
    )
    .is_err());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn remote_req_round_trip_leaves_response_open_and_retains_exact_close_after_prune() {
    let x = Fixture::new(Audience::Private);
    let name = ReqName::new("REQ-023_full-name.md").unwrap();
    let source_refs = x
        .origin
        .each_ref()
        .map(|r| g(r.path(), &["show-ref", "refs/heads/main", "refs/heads/dev"]));
    assert!(x.publish(Side::Recipient, Action::Acknowledge).is_err());
    assert!(x
        .publish(Side::Sender, send(&name, None, "private body\n"))
        .is_err());
    assert_eq!(
        x.publish(Side::Sender, Action::Offer),
        Ok(Outcome::Published)
    );
    assert!(x
        .publish(Side::Sender, send(&name, None, "private body\n"))
        .is_err());
    assert_eq!(
        x.publish(Side::Recipient, Action::Acknowledge),
        Ok(Outcome::Published)
    );
    assert_eq!(
        x.publish(Side::Sender, send(&name, None, "private body\n")),
        Ok(Outcome::Published)
    );
    assert_eq!(
        x.publish(Side::Sender, send(&name, None, "private body\n")),
        Ok(Outcome::AlreadyCurrent)
    );
    let recipient = x.storage(Side::Recipient);
    let snapshot = recipient.snapshot().unwrap();
    assert_eq!(snapshot.requests(), [name.clone()]);
    let open = snapshot.progress(&name).unwrap().open.unwrap();
    assert_eq!(open.markdown, "private body\n");
    assert!(snapshot
        .close_intent(&open.request, CloseVia::SenderImplementation)
        .is_err());
    assert_eq!(
        snapshot.publish(Action::Respond {
            request: &open.request,
            expected_response: None,
            markdown: "answer\n",
            disclosure: Disclosure::Private,
        }),
        Ok(Outcome::Published)
    );
    let sender = x.storage(Side::Sender);
    let snapshot = sender.snapshot().unwrap();
    let progress = snapshot.progress(&name).unwrap();
    assert!(progress.closed.is_empty());
    assert_eq!(
        progress.open.unwrap().response.unwrap().markdown,
        "answer\n"
    );
    let pending = snapshot
        .close_intent(&open.request, CloseVia::SenderConfirmation)
        .unwrap();
    let saved = serde_json::to_vec(&pending).unwrap();
    drop(snapshot);

    let resumed: CloseIntent = serde_json::from_slice(&saved).unwrap();
    assert_eq!(
        x.publish(Side::Sender, Action::Close(&resumed)),
        Ok(Outcome::Published)
    );
    assert_eq!(
        x.publish(Side::Sender, Action::Close(&resumed)),
        Ok(Outcome::AlreadyCurrent)
    );
    let before_prune = x.recorded(Side::Recipient, &name);
    assert!(before_prune.open.is_none());
    assert!(!before_prune.closed[0].recipient_absent);
    let closure = &before_prune.closed[0].closure;
    assert!(closure.allows_prune(&open.request));
    assert!(!closure.allows_prune(&RequestRevision::new(x.binding(), &name, b"new")));
    assert_eq!(
        x.publish(Side::Recipient, Action::RecordAbsence(closure)),
        Ok(Outcome::Published)
    );
    assert_eq!(
        x.publish(Side::Recipient, Action::RecordAbsence(closure)),
        Ok(Outcome::AlreadyCurrent)
    );
    assert_eq!(
        x.publish(Side::Sender, send(&name, None, "private body\n")),
        Ok(Outcome::AlreadyCurrent)
    );
    assert!(x.recorded(Side::Sender, &name).closed[0].recipient_absent);
    for (i, remote) in x.origin.iter().enumerate() {
        let root = g(remote.path(), &["rev-list", "--max-parents=0", REF]);
        assert!(g(remote.path(), &["ls-tree", "-r", &root]).is_empty());
        assert_eq!(
            g(
                remote.path(),
                &["show-ref", "refs/heads/main", "refs/heads/dev"]
            ),
            source_refs[i]
        );
        let files = g(remote.path(), &["ls-tree", "-r", "--name-only", REF]);
        assert_eq!(
            files,
            format!(
                "docs/InOutBox/req-exchange/{}/binding.json",
                x.binding().key().unwrap()
            )
        );
        let manifest = g(remote.path(), &["show", &format!("{REF}:{files}")]);
        assert!(!manifest.contains("not-for-the-wire"));
        assert!(!manifest.contains("private body"));
        assert!(!manifest.contains("answer"));
    }
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn remote_req_proves_long_fast_forward_in_batches_but_rejects_rewind() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut fixture = Fixture::new(Audience::Private);
    fixture.establish();
    let origin = fixture.origin[0].path();
    let original = g(origin, &["rev-parse", REF]);
    let previous = [None, Some(original.clone())];
    let mut input = format!("reset {REF}\nfrom {original}\n\n");
    // Append many legitimate empty commits without spawning Git per commit.
    for second in 1..=260 {
        input.push_str(&format!(
            "commit {REF}\ncommitter Fixture <fixture@example.invalid> {second} +0000\ndata 4\nnext\n\n"
        ));
    }
    let mut import = Command::new(&fixture.git.0)
        .current_dir(origin)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    import
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    assert!(import.wait().unwrap().success());
    let latest = g(origin, &["rev-parse", REF]);
    assert_eq!(
        g(
            origin,
            &["rev-list", "--count", &format!("{original}..{latest}")]
        ),
        "260"
    );
    let now = Instant::now();
    fixture.discovery.checked = now;
    fixture.writers[1].checked = now;
    fixture.facts[1].checked = now;

    let continuity = Continuity::default();
    let store = fixture.storage(Side::Recipient);
    let check = |prior| {
        store
            .snapshot()
            .unwrap()
            .checkpoint_refs(&continuity, prior)
    };
    assert_eq!(check(&previous), Err(Error::HistoryPending));
    assert_eq!(check(&previous), Err(Error::HistoryPending));
    let advanced = check(&previous).unwrap();
    assert_eq!(advanced[1].as_deref(), Some(latest.as_str()));

    g(origin, &["update-ref", REF, &original, &latest]);
    assert!(matches!(
        check(&advanced),
        Err(Error::Invalid(_) | Error::RefMoved)
    ));
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn remote_req_ref_race_stale_response_close_and_callback_cannot_regress() {
    let x = Fixture::new(Audience::Private);
    let name = ReqName::new("REQ-021.md").unwrap();
    x.establish();
    let sender = x.storage(Side::Sender);
    let laggard = sender.snapshot().unwrap();
    x.publish(Side::Sender, send(&name, None, "v1")).unwrap();
    assert_eq!(
        laggard.publish(send(&name, None, "race")),
        Err(Error::RefMoved)
    );
    let v1 = x.recorded(Side::Sender, &name).open.unwrap().request;
    let old_close = sender
        .snapshot()
        .unwrap()
        .close_intent(&v1, CloseVia::SenderImplementation)
        .unwrap();
    x.publish(
        Side::Recipient,
        Action::Respond {
            request: &v1,
            expected_response: None,
            markdown: "old answer",
            disclosure: Disclosure::Private,
        },
    )
    .unwrap();
    x.publish(Side::Sender, send(&name, Some(&v1.body), "v2"))
        .unwrap();
    let open = x.recorded(Side::Sender, &name).open.unwrap();
    assert!(open.response.is_none());
    assert_eq!(open.stale_response, Some(Revision::of(b"old answer")));
    assert!(x.publish(Side::Sender, Action::Close(&old_close)).is_err());
    assert!(x
        .publish(
            Side::Recipient,
            Action::Respond {
                request: &v1,
                expected_response: None,
                markdown: "late",
                disclosure: Disclosure::Private,
            }
        )
        .is_err());
    let late = sender.snapshot().unwrap();
    let current_close = late
        .close_intent(&open.request, CloseVia::SenderImplementation)
        .unwrap();
    x.publish(Side::Sender, Action::Close(&current_close))
        .unwrap();
    let mut checkpoint = Checkpoint::new(x.binding(), &name);
    let current = sender
        .snapshot()
        .unwrap()
        .settle(&mut checkpoint, 0)
        .unwrap();
    assert_eq!(current.closed.len(), 1);
    let mut restarted: Checkpoint =
        serde_json::from_slice(&serde_json::to_vec(&checkpoint).unwrap()).unwrap();
    assert!(late.settle(&mut restarted, 0).is_err()); // B won before A returned.
    assert!(late.settle(&mut restarted, 1).unwrap().open.is_none()); // Also suppress replay by digest.
    assert_eq!(
        x.publish(Side::Sender, send(&name, None, "v2")),
        Ok(Outcome::AlreadyCurrent)
    );
    assert_eq!(
        x.publish(Side::Sender, send(&name, None, "v3")),
        Ok(Outcome::Published)
    );
    let progress = x.recorded(Side::Sender, &name);
    assert_eq!(progress.open.unwrap().markdown, "v3");
    assert_eq!(progress.closed.len(), 1);
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn mismatched_scope_public_payload_or_revoked_ack_does_not_authorize_send() {
    let mut x = Fixture::new(Audience::ApprovedPublic);
    let name = ReqName::new("REQ-001.md").unwrap();
    assert!(ExchangeStorage::new(
        &x.git,
        &x.discovery,
        &x.writers[1],
        &x.facts[1],
        &x.approvals[0],
        x.attestation.clone()
    )
    .is_err());
    let wrong_project = discovery();
    let wrong_binding = wrong_project.bind(&x.facts[0]).unwrap();
    assert_eq!(x.binding().key(), wrong_binding.key());
    assert_ne!(x.binding(), &wrong_binding);
    assert!(ExchangeStorage::new(
        &x.git,
        &wrong_project,
        &x.writers[0],
        &x.facts[0],
        &x.approvals[0],
        x.attestation.clone()
    )
    .is_err());
    x.establish();
    let public_send = || Action::Send {
        name: &name,
        expected_active: None,
        markdown: "reviewed public body",
        disclosure: Disclosure::ExplicitlyPublic,
    };
    assert!(x
        .publish(Side::Sender, send(&name, None, "private"))
        .is_err());
    let sender = x.storage(Side::Sender);
    let already_read_ack = sender.snapshot().unwrap();
    x.publish(Side::Recipient, Action::RevokeAcknowledgement)
        .unwrap();
    assert!(!x.recorded(Side::Sender, &name).acknowledged);
    assert_eq!(
        already_read_ack.publish(public_send()),
        Err(Error::RefMoved)
    );
    assert!(x.publish(Side::Sender, public_send()).is_err());
    assert!(x.publish(Side::Recipient, Action::Acknowledge).is_err());
    x.approvals[1] = Approval::approve_metadata(
        &x.discovery,
        &x.writers[1],
        &x.facts[1],
        Side::Recipient,
        Audience::ApprovedPublic,
    )
    .unwrap();
    x.publish(Side::Recipient, Action::Acknowledge).unwrap();
    assert_eq!(
        x.publish(Side::Sender, public_send()),
        Ok(Outcome::Published)
    );
    let reapproved = Approval::approve_metadata(
        &wrong_project,
        &x.writers[0],
        &x.facts[0],
        Side::Sender,
        Audience::ApprovedPublic,
    )
    .unwrap();
    let drift = ExchangeStorage::new(
        &x.git,
        &wrong_project,
        &x.writers[0],
        &x.facts[0],
        &reapproved,
        x.attestation.clone(),
    )
    .unwrap()
    .fixture_urls(x.origin[0].path(), x.origin[1].path());
    assert!(drift.snapshot().is_err());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn large_manifest_preserves_history_through_withdrawal_and_renewal() {
    let mut fixture = Fixture::new(Audience::Private);
    let approval = &fixture.approvals[0];
    let key = fixture.binding().key().unwrap();
    let body = vec![b'x'; wire::MAX_MARKDOWN as usize];
    let body_hash = Revision::of(&body);
    let files = wire::Lane::new(approval, fixture.attestation.clone())
        .encode()
        .unwrap();
    let mut manifest: serde_json::Value = serde_json::from_slice(&files[wire::MANIFEST]).unwrap();
    manifest["state"]["offer"]
        .as_object_mut()
        .unwrap()
        .remove("attestation");
    // Exercise the full Markdown allowance independently of the manifest.
    let names: Vec<_> = (0..16).map(|i| format!("REQ-{i:02}.md")).collect();
    manifest["state"]["requests"] = serde_json::Value::Array(
        names
            .iter()
            .map(|name| serde_json::json!({"name": name, "active": body_hash, "retired": []}))
            .collect(),
    );

    let count = 40_000;
    manifest["state"]["requests"][0]["retired"] = serde_json::Value::Array(
        (0..count)
            .map(|i| {
                serde_json::json!({
                    "body": format!("{i:064x}"), "closed_via": "sender_confirmation"
                })
            })
            .collect(),
    );
    let bytes = serde_json::to_vec(&manifest).unwrap();
    assert!(bytes.len() > wire::MAX_MARKDOWN_TOTAL);

    let mut files: BTreeMap<_, _> = names.into_iter().map(|name| (name, body.clone())).collect();
    files.insert(wire::MANIFEST.to_owned(), bytes);
    let dir = format!("docs/InOutBox/req-exchange/{key}");
    let bare = fixture.origin[0].path();
    let changes: Vec<_> = files
        .into_iter()
        .map(|(filename, bytes)| git_sync::FileChange {
            rel_path: PathBuf::from(&dir).join(filename),
            content: Some(git_sync::FileContent::Bytes(bytes)),
        })
        .collect();
    let base = g(bare, &["rev-parse", "refs/heads/dev"]);
    let full = git_sync::commit_files_onto_rev(
        &fixture.git,
        bare,
        &base,
        &changes,
        "seed full active manifest",
        "Fixture",
        "fixture@example.invalid",
    )
    .unwrap()
    .unwrap();
    g(bare, &["update-ref", REF, &full]);

    // Another installation can retire its own grant in the same manifest.
    // The standing grant and all its Markdown remain intact.
    let manifest_path = format!("{dir}/{}", wire::MANIFEST);
    let mut other = approval.clone();
    other.consent = uuid::Uuid::new_v4();
    let deadline = Instant::now() + std::time::Duration::from_secs(FRESH_SECONDS);
    let other_storage = ExchangeStorage::for_revocation(
        &fixture.git,
        &fixture.writers[0],
        &other,
        fixture.attestation.clone(),
        deadline,
    )
    .unwrap()
    .fixture_urls(bare, fixture.origin[1].path());
    assert_eq!(
        other_storage
            .snapshot()
            .unwrap()
            .publish(Action::WithdrawOffer),
        Ok(Outcome::Published)
    );
    let other_retired = other_storage.snapshot().unwrap();
    assert!(other_retired.own_consent_retired());
    assert_eq!(
        other_retired.publish(Action::WithdrawOffer),
        Ok(Outcome::AlreadyCurrent)
    );
    let delta = g(bare, &["diff", "--name-only", &full, REF]);
    assert_eq!(delta, manifest_path);

    let storage = fixture.revocation_storage(deadline);
    let before = storage.snapshot().unwrap();
    assert!(!before.own_consent_retired());
    assert_eq!(
        before.publish(Action::WithdrawOffer),
        Ok(Outcome::Published)
    );
    let after = storage.snapshot().unwrap();
    assert!(after.own_consent_retired());
    assert_eq!(
        after.publish(Action::WithdrawOffer),
        Ok(Outcome::AlreadyCurrent)
    );
    assert_eq!(
        g(bare, &["ls-tree", "-r", "--name-only", REF, "--", &dir]),
        manifest_path
    );
    let stored = g(bare, &["show", &format!("{REF}:{manifest_path}")]);
    assert!(stored.len() > wire::MAX_MARKDOWN_TOTAL);
    let withdrawn: serde_json::Value = serde_json::from_str(&stored).unwrap();
    let mut revoked = [approval.consent, other.consent];
    revoked.sort();
    assert_eq!(
        withdrawn["state"]["revoked_consents"],
        serde_json::json!(revoked)
    );
    let history = withdrawn["state"]["requests"][0]["retired"]
        .as_array()
        .unwrap();
    assert_eq!(history.len(), count + 1);
    assert_eq!(
        history
            .iter()
            .filter(|r| r["closed_via"] == "sender_confirmation")
            .count(),
        count
    );
    assert!(history
        .iter()
        .any(|r| r["body"] == serde_json::json!(body_hash) && r["closed_via"].is_null()));
    fixture.approvals[0] = other;
    assert!(fixture.publish(Side::Sender, Action::Offer).is_err());
    fixture.approvals[0].consent = uuid::Uuid::new_v4();
    assert_eq!(
        fixture.publish(Side::Sender, Action::Offer),
        Ok(Outcome::Published)
    );
    fixture
        .publish(Side::Recipient, Action::Acknowledge)
        .unwrap();
    let new_name = ReqName::new("REQ-after-renewal.md").unwrap();
    fixture
        .publish(Side::Sender, send(&new_name, None, "new request"))
        .unwrap();
    assert_eq!(
        fixture
            .recorded(Side::Recipient, &new_name)
            .open
            .unwrap()
            .markdown,
        "new request"
    );
}

#[test]
fn rejects_unbound_wrong_writer_and_over_budget_wire() {
    let fixture = Fixture::new(Audience::Private);
    let b = fixture.binding();
    let key = b.key().unwrap();
    let original = wire::Lane::new(&fixture.approvals[0], fixture.attestation.clone())
        .encode()
        .unwrap();
    for side in [Side::Sender, Side::Recipient] {
        assert_eq!(
            wire::Lane::decode(b, side, &key, &original).is_ok(),
            side == Side::Sender
        );
    }
    let check = |files: BTreeMap<String, Vec<u8>>| {
        assert!(wire::Lane::decode(b, Side::Sender, &key, &files).is_err());
    };
    let mut extra = original.clone();
    extra.insert(
        "REQ-001.impl.md".into(),
        b"recipient forged implementation".to_vec(),
    );
    check(extra);
    let mut legacy = original.clone();
    let mut manifest: serde_json::Value = serde_json::from_slice(&legacy[wire::MANIFEST]).unwrap();
    manifest["state"]["offer"]["binding"]["sender_writer"]
        .as_object_mut()
        .unwrap()
        .remove("github_id")
        .unwrap();
    legacy.insert(
        wire::MANIFEST.into(),
        serde_json::to_vec(&manifest).unwrap(),
    );
    check(legacy);
    let mut oversized = original.clone();
    oversized.insert(
        "REQ-001.md".into(),
        vec![b'x'; wire::MAX_MARKDOWN as usize + 1],
    );
    assert_eq!(
        wire::Lane::decode(b, Side::Sender, &key, &oversized).err(),
        Some(Error::Invalid("REQ Markdown exceeds its byte budget"))
    );
    let mut many = original.clone();
    for i in 0..17 {
        many.insert(
            format!("REQ-{i:02}.md"),
            vec![b'x'; wire::MAX_MARKDOWN as usize],
        );
    }
    assert_eq!(
        wire::Lane::decode(b, Side::Sender, &key, &many).err(),
        Some(Error::Invalid("REQ Markdown exceeds its total byte budget"))
    );
    let mut unknown = original.clone();
    let manifest = unknown.get_mut(wire::MANIFEST).unwrap();
    manifest.pop();
    manifest.extend_from_slice(b",\"untyped\":true}");
    check(unknown);
    for bad in [
        "../REQ-001.md",
        "REQ-001.RESPONSE.md",
        "REQ-001.impl.md",
        "NOTE-001.md",
    ] {
        assert!(ReqName::new(bad).is_err(), "{bad}");
    }
}

/// The revocation deadline machinery under a controlled clock: a session
/// whose ticket is nearly expired reports pressure and clamps every
/// operation budget to the remaining slice, while a session with a full
/// ticket keeps the generous caps. Under pressure the continuity proof
/// defers optional history work instead of starting it.
#[test]
fn revocation_deadline_clamps_io_and_defers_under_pressure() {
    let x = Fixture::new(Audience::Private);
    let full = x.revocation_storage(Instant::now() + std::time::Duration::from_secs(3600));
    assert!(!full.under_pressure());
    let cap = std::time::Duration::from_secs(20);
    let before = std::time::Instant::now();
    let full_deadline = full.operation_deadline(cap);
    assert!(full_deadline >= before + cap);
    assert!(full_deadline <= std::time::Instant::now() + cap);

    let nearly_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let nearly = x.revocation_storage(nearly_deadline);
    assert!(nearly.under_pressure());
    assert_eq!(nearly.operation_deadline(cap), nearly_deadline);

    let elapsed = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let expired = x.revocation_storage(elapsed);
    assert!(expired.under_pressure());
    assert_eq!(expired.operation_deadline(cap), elapsed);
    assert!(matches!(expired.snapshot(), Err(Error::Read { .. })));
}

#[test]
fn foreign_tree_and_peer_read_failure_do_not_create_writer_ref() {
    let x = Fixture::new(Audience::Private);
    let d = tempfile::tempdir().unwrap();
    g(d.path(), &["init", "-b", "dev"]);
    std::fs::write(d.path().join("private-code.txt"), b"do not move").unwrap();
    g(d.path(), &["add", "private-code.txt"]);
    g(
        d.path(),
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "foreign content",
        ],
    );
    g(
        d.path(),
        &[
            "push",
            x.origin[1].path().to_str().unwrap(),
            &format!("HEAD:{REF}"),
        ],
    );
    assert!(
        matches!(x.publish(Side::Sender, Action::Offer), Err(Error::Read { repo, .. }) if repo == RECIPIENT)
    );
    assert!(git_sync::rev_parse(&x.git, x.origin[0].path(), REF)
        .unwrap()
        .is_none());
    assert!(std::fs::remove_dir_all(x.origin[1].path()).is_ok());
    // Keep the test-only URL an existing local directory, but remove the
    // repository behind that URL so the adapter must report a read failure.
    std::fs::create_dir(x.origin[1].path()).unwrap();
    assert!(
        matches!(x.publish(Side::Sender, Action::Offer), Err(Error::Read { repo, .. }) if repo == RECIPIENT)
    );
    assert!(git_sync::rev_parse(&x.git, x.origin[0].path(), REF)
        .unwrap()
        .is_none());
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn permitted_bare_read_does_not_mean_permitted_own_write() {
    let x = Fixture::new(Audience::Private);
    let name = ReqName::new("REQ-042.md").unwrap();
    x.establish();
    x.publish(Side::Sender, send(&name, None, "body")).unwrap();
    let remote = x.origin[1].path();
    let old = g(remote, &["rev-parse", REF]);
    // Ref is still advertised by receive-pack, but the push is denied by
    // policy; a hidden ref would be reported by Git as a stale lease instead.
    let hooks = remote.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    g(
        remote,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    let hook = hooks.join("pre-receive");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let storage = x.storage(Side::Recipient);
    let session = storage.snapshot().unwrap();
    let open = session.progress(&name).unwrap().open.unwrap();
    assert!(matches!(session.publish(Action::Respond {
        request: &open.request, expected_response: None, markdown: "answer", disclosure: Disclosure::Private,
    }), Err(Error::Write { repo, .. }) if repo == RECIPIENT));
    assert_eq!(g(remote, &["rev-parse", REF]), old);
    assert!(x
        .recorded(Side::Sender, &name)
        .open
        .unwrap()
        .response
        .is_none());
}

#[test]
fn discovers_from_canonical_bare_objects_and_verifies_non_shared_writer_checkout_separately() {
    use crate::sync::topology;
    let mut fixture = Fixture::new(Audience::Private);
    let remote = fixture.origin[0].path();
    let anchor_work = tempfile::tempdir().unwrap();
    g(anchor_work.path(), &["init", "-b", "dev"]);
    let structure = ss::ProjectStructure {
        format: ss::STRUCTURE_FORMAT,
        project: ss::StructProject {
            name: "Private project".into(),
            project_type: "standard".into(),
        },
        main: ss::StructMain {
            login: "owner".into(),
            dev_branch: "dev".into(),
        },
        repos: vec![ss::StructRepo {
            github: SENDER.into(),
            role: "server".into(),
            share_specs: None,
        }],
        microservices: vec!["Mail".into()],
        participants: Vec::new(),
        topology: Some(fixture.discovery.anchor.pointer.clone()),
        former: Vec::new(),
        public_ok: false,
        peers: Vec::new(),
    };
    let parts = topology::part_list(&structure);
    let connections = vec![topology::Connection {
        server: SENDER.into(),
        microservice_server: RECIPIENT.into(),
        name: "Mail".into(),
    }];
    let payload = topology::Payload {
        format: 1,
        project_uuid: fixture.discovery.anchor.pointer.project_uuid,
        name: structure.project.name.clone(),
        project_type: structure.project.project_type.clone(),
        routes: topology::routes(&parts, &connections).unwrap(),
        parts,
        connections,
        handover: None,
    };
    std::fs::create_dir_all(anchor_work.path().join(".sdh")).unwrap();
    std::fs::write(
        anchor_work.path().join(ss::STRUCTURE_REL_PATH),
        ss::serialize_structure(&structure),
    )
    .unwrap();
    std::fs::write(
        anchor_work.path().join(topology::PATH),
        serde_json::to_vec(&payload).unwrap(),
    )
    .unwrap();
    g(anchor_work.path(), &["add", ".sdh"]);
    g(
        anchor_work.path(),
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "canonical structure",
        ],
    );
    g(
        anchor_work.path(),
        &[
            "push",
            "--force",
            remote.to_str().unwrap(),
            "HEAD:refs/heads/dev",
        ],
    );
    drop(anchor_work);

    let db = AppDb::new(":memory:".into()).unwrap();
    db.set_setting("github_login", "another").unwrap();
    topology::TEST_ORIGINS.with(|origins| {
        origins
            .borrow_mut()
            .insert(SENDER.into(), remote.to_str().unwrap().into())
    });
    let discovery = Discovery::fetch(
        &db,
        &fixture.git,
        &fixture.discovery.anchor,
        &fixture.discovery.endpoints,
    );
    topology::TEST_ORIGINS.with(|origins| origins.borrow_mut().remove(SENDER));
    let discovery = discovery.unwrap();
    assert_eq!(
        &discovery.bind(&fixture.facts[1]).unwrap(),
        fixture.binding()
    );
    assert_eq!(
        discovery.anchor_revision(),
        g(remote, &["rev-parse", "refs/heads/dev"])
    );

    let writer_root = tempfile::tempdir().unwrap();
    g(writer_root.path(), &["init", "-b", "local-only"]);
    let writer_url = git_sync::github_clone_url(RECIPIENT);
    g(
        writer_root.path(),
        &["remote", "add", "origin", &writer_url],
    );
    let row = db
        .force_insert_github_repo(RECIPIENT, None, None, None, None, Some(8))
        .unwrap();
    db.set_repo_local_path(row.id, writer_root.path().to_str())
        .unwrap();
    assert!(!db.get_shared_state(row.id).unwrap().shared_mode);
    let writer = LocalWriter::verify(&db, &fixture.git, row.id).unwrap();
    assert_eq!(writer.repo, RECIPIENT);
    db.set_setting("github_login", "owner").unwrap();
    assert!(LocalWriter::verify(&db, &fixture.git, row.id).is_err());
    db.set_setting("github_login", "another").unwrap();
    g(
        writer_root.path(),
        &[
            "remote",
            "set-url",
            "origin",
            &git_sync::github_clone_url(SENDER),
        ],
    );
    assert!(LocalWriter::verify(&db, &fixture.git, row.id).is_err());
    g(
        writer_root.path(),
        &["remote", "set-url", "origin", &writer_url],
    );

    fixture.discovery = discovery;
    fixture.writers[1] = LocalWriter::verify(&db, &fixture.git, row.id).unwrap();
    assert_eq!(
        fixture.publish(Side::Sender, Action::Offer),
        Ok(Outcome::Published)
    );
    assert_eq!(
        fixture.publish(Side::Recipient, Action::Acknowledge),
        Ok(Outcome::Published)
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn revocation_session_publishes_only_withdrawal_actions() {
    let x = Fixture::new(Audience::Private);
    x.establish();
    let name = ReqName::new("REQ-001.md").unwrap();
    let revoke_publish = |side: Side, action: Action<'_>| {
        let i = index(side);
        ExchangeStorage::for_revocation(&x.git, &x.writers[i], &x.approvals[i], x.attestation.clone(), std::time::Instant::now() + std::time::Duration::from_secs(3600))
            .unwrap()
            .fixture_urls(x.origin[0].path(), x.origin[1].path())
            .snapshot()
            .unwrap()
            .publish(action)
    };
    // No delivery action and no consent re-arming passes the storage
    // boundary of a revocation session, however the lane looks.
    for side in [Side::Sender, Side::Recipient] {
        assert!(revoke_publish(side, send(&name, None, "body")).is_err());
        assert!(revoke_publish(side, Action::Offer).is_err());
        assert!(revoke_publish(side, Action::Acknowledge).is_err());
    }
    // Exactly the two withdrawal actions pass the same boundary.
    assert_eq!(
        revoke_publish(Side::Sender, Action::WithdrawOffer),
        Ok(Outcome::Published)
    );
    assert_eq!(
        revoke_publish(Side::Recipient, Action::RevokeAcknowledgement),
        Ok(Outcome::Published)
    );
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn revoke_before_first_acknowledgement_retires_the_consent() {
    let mut x = Fixture::new(Audience::Private);
    x.establish();
    // The wire already records approval A as revoked.
    assert_eq!(
        x.publish(Side::Recipient, Action::RevokeAcknowledgement),
        Ok(Outcome::Published)
    );
    // Approval B is allocated but revoked before its first acknowledgement:
    // the retired set must not be left with a live copy of B able to
    // acknowledge later.
    x.approvals[1] = Approval::approve_metadata(
        &x.discovery,
        &x.writers[1],
        &x.facts[1],
        Side::Recipient,
        Audience::Private,
    )
    .unwrap();
    x.publish(Side::Recipient, Action::RevokeAcknowledgement)
        .unwrap();
    assert!(x.publish(Side::Recipient, Action::Acknowledge).is_err());
    // A genuinely fresh renewal approval may still cross the tombstone.
    x.approvals[1] = Approval::approve_metadata(
        &x.discovery,
        &x.writers[1],
        &x.facts[1],
        Side::Recipient,
        Audience::Private,
    )
    .unwrap();
    assert_eq!(
        x.publish(Side::Recipient, Action::Acknowledge),
        Ok(Outcome::Published)
    );
}

/// Upgrade of pre-attestation lanes: the round-5 wire shape carries the
/// writer-visibility enum but no attestation token. Decoded today — even
/// as fully public lanes whose acknowledgement already names the standing
/// offer — they must not complete the handshake: absence is unknown, not
/// a posture. The owning writer's ordinary republish then heals the lane
/// without any format migration.
#[test]
fn pre_attestation_lanes_hold_then_heal_on_republish() {
    let x = Fixture::new(Audience::ApprovedPublic);
    let name = ReqName::new("REQ-0x.md").unwrap();
    // Build the live handshake in memory: the sender offer and the
    // recipient acknowledgement answering exactly its consent.
    let sender = wire::apply(
        &x.approvals[0],
        &x.attestation,
        None,
        None,
        Action::Offer,
    )
    .unwrap();
    let recipient = wire::apply(
        &x.approvals[1],
        &x.attestation,
        None,
        Some(&sender),
        Action::Acknowledge,
    )
    .unwrap();
    let sender = wire::apply(
        &x.approvals[0],
        &x.attestation,
        Some(&sender),
        Some(&recipient),
        Action::Send {
            name: &name,
            expected_active: None,
            markdown: "existing request",
            disclosure: Disclosure::ExplicitlyPublic,
        },
    )
    .unwrap();
    let attested = wire::progress(Some(&sender), Some(&recipient), &x.attestation, &name);
    let request = attested.open.unwrap().request;
    let recipient = wire::apply(
        &x.approvals[1],
        &x.attestation,
        Some(&recipient),
        Some(&sender),
        Action::Respond {
            request: &request,
            expected_response: None,
            markdown: "existing response",
            disclosure: Disclosure::ExplicitlyPublic,
        },
    )
    .unwrap();
    let existing_response = Revision::of(b"existing response");

    // Rewrite both lanes into the serialized round-5 shape: the exact same
    // consent UUIDs and offer binding, the legacy audience enum in place of
    // the attestation token.
    let legacy = |lane: &wire::Lane, inner: &str| {
        let mut files = lane.encode().unwrap();
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&files[wire::MANIFEST]).unwrap();
        let target = manifest["state"][inner].as_object_mut().unwrap();
        target.remove("attestation");
        target.insert(
            "audience".into(),
            serde_json::Value::String("approved_public".into()),
        );
        files.insert(
            wire::MANIFEST.into(),
            serde_json::to_vec(&manifest).unwrap(),
        );
        files
    };
    let key = x.binding().key().unwrap();
    let sender_legacy = wire::Lane::decode(
        x.binding(),
        Side::Sender,
        &key,
        &legacy(&sender, "offer"),
    )
    .unwrap();
    let recipient_legacy = wire::Lane::decode(
        x.binding(),
        Side::Recipient,
        &key,
        &legacy(&recipient, "acknowledgement"),
    )
    .unwrap();

    // The acknowledgement still names the exact standing offer consent —
    // the binding round 5 already guaranteed — yet the handshake must not
    // complete: neither lane attests anything.
    let offer_consent = sender_legacy.active_consent().unwrap();
    assert!(recipient_legacy.acknowledges(offer_consent));
    let assert_held = |sender: &wire::Lane, recipient: &wire::Lane| {
        let held = wire::progress(Some(sender), Some(recipient), &x.attestation, &name);
        assert!(!held.acknowledged, "{held:?}");
        assert!(held.open.is_none(), "{held:?}");
        assert!(wire::apply(
            &x.approvals[0],
            &x.attestation,
            Some(sender),
            Some(recipient),
            Action::Send {
                name: &name,
                expected_active: Some(&request.body),
                markdown: "new request",
                disclosure: Disclosure::ExplicitlyPublic,
            },
        )
        .is_err());
        assert!(wire::apply(
            &x.approvals[1],
            &x.attestation,
            Some(recipient),
            Some(sender),
            Action::Respond {
                request: &request,
                expected_response: Some(&existing_response),
                markdown: "new response",
                disclosure: Disclosure::ExplicitlyPublic,
            },
        )
        .is_err());
    };
    assert_held(&sender_legacy, &recipient_legacy);

    // One ordinary republish of each lane over its decoded legacy state
    // re-attests the current posture: no migration, no format bump.
    let sender_healed = wire::apply(
        &x.approvals[0],
        &x.attestation,
        Some(&sender_legacy),
        Some(&recipient_legacy),
        Action::Offer,
    )
    .unwrap();
    assert_held(&sender_healed, &recipient_legacy);
    let recipient_healed = wire::apply(
        &x.approvals[1],
        &x.attestation,
        Some(&recipient_legacy),
        Some(&sender_healed),
        Action::Acknowledge,
    )
    .unwrap();
    let healed = wire::progress(
        Some(&sender_healed),
        Some(&recipient_healed),
        &x.attestation,
        &name,
    );
    assert!(healed.acknowledged, "{healed:?}");
    let open = healed.open.unwrap();
    assert_eq!(open.request, request);
    assert_eq!(open.response.unwrap().revision, existing_response);
}

#[test]
fn anchor_visibility_change_holds_delivery_until_both_grants_renew() {
    let mut x = Fixture::new(Audience::Private);
    let anchor = "owner/anchor";
    for approval in &mut x.approvals {
        approval.binding.anchor.pointer.anchor = anchor.into();
    }
    let mut audiences = BTreeMap::from([
        (SENDER.into(), Visibility::Private),
        (RECIPIENT.into(), Visibility::Private),
        (anchor.into(), Visibility::Private),
    ]);
    let old = visibility_attestation(&audiences);
    audiences.insert(anchor.into(), Visibility::Public);
    let renewed = visibility_attestation(&audiences);
    assert_ne!(old, renewed);

    let name = ReqName::new("REQ-anchor.md").unwrap();
    let [sender, recipient] = &x.approvals;
    let offer = wire::apply(sender, &old, None, None, Action::Offer).unwrap();
    let ack = wire::apply(recipient, &old, None, Some(&offer), Action::Acknowledge).unwrap();
    let offer = wire::apply(
        sender,
        &old,
        Some(&offer),
        Some(&ack),
        send(&name, None, "original request"),
    )
    .unwrap();
    assert!(wire::progress(Some(&offer), Some(&ack), &old, &name).acknowledged);
    assert!(!wire::progress(Some(&offer), Some(&ack), &renewed, &name).acknowledged);
    assert!(wire::apply(sender, &renewed, Some(&offer), Some(&ack), Action::Offer).is_err());
    assert!(wire::apply(
        recipient,
        &renewed,
        Some(&ack),
        Some(&offer),
        Action::Acknowledge,
    )
    .is_err());

    let ack = wire::apply(
        recipient,
        &old,
        Some(&ack),
        None,
        Action::RevokeAcknowledgement,
    )
    .unwrap();
    let mut renewed_recipient = recipient.clone();
    renewed_recipient.consent = uuid::Uuid::new_v4();
    let ack = wire::apply(
        &renewed_recipient,
        &renewed,
        Some(&ack),
        Some(&offer),
        Action::Acknowledge,
    )
    .unwrap();
    assert!(ack.acknowledges(sender.consent));
    for posture in [&old, &renewed] {
        let progress = wire::progress(Some(&offer), Some(&ack), posture, &name);
        assert!(!progress.acknowledged);
        assert!(progress.open.is_none());
    }

    let offer = wire::apply(sender, &old, Some(&offer), None, Action::WithdrawOffer).unwrap();
    let mut renewed_sender = sender.clone();
    renewed_sender.consent = uuid::Uuid::new_v4();
    let offer = wire::apply(&renewed_sender, &renewed, Some(&offer), None, Action::Offer).unwrap();
    assert!(!wire::progress(Some(&offer), Some(&ack), &renewed, &name).acknowledged);
    let ack = wire::apply(
        &renewed_recipient,
        &renewed,
        Some(&ack),
        Some(&offer),
        Action::Acknowledge,
    )
    .unwrap();
    let offer = wire::apply(
        &renewed_sender,
        &renewed,
        Some(&offer),
        Some(&ack),
        send(&name, None, "renewed request"),
    )
    .unwrap();
    let progress = wire::progress(Some(&offer), Some(&ack), &renewed, &name);
    assert_eq!(progress.open.unwrap().markdown, "renewed request");
}

/// The recipient-first renewal ordering: after both repositories flip
/// public, the recipient may renew before the sender. Its acknowledgement
/// then answers the sender's still-standing private offer — the consent
/// binding matches, but the audiences do not, and the handshake must not
/// complete: delivery on the wire stays closed until the sender renews
/// and the recipient acknowledges the renewed offer.
#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn a_private_offer_cannot_complete_a_publicly_renewed_handshake() {
    let x = Fixture::new(Audience::Private);
    x.establish();
    let name = ReqName::new("REQ-001_a.md").unwrap();
    assert_eq!(
        x.publish(Side::Sender, send(&name, None, "private body")),
        Ok(Outcome::Published)
    );
    let before = x.recorded(Side::Sender, &name);
    assert!(before.acknowledged);
    assert!(before.open.is_some());

    // The recipient renews first under the now-public visibility: a fresh
    // consent and an ApprovedPublic approval, acknowledging the sender's
    // still-standing private offer.
    let recipient_facts = evidence("another", [7, 8], Audience::ApprovedPublic);
    let recipient_approval = Approval::approve_metadata(
        &x.discovery,
        &x.writers[1],
        &recipient_facts,
        Side::Recipient,
        Audience::ApprovedPublic,
    )
    .unwrap();
    let recipient_storage = ExchangeStorage::new(
        &x.git,
        &x.discovery,
        &x.writers[1],
        &recipient_facts,
        &recipient_approval,
        attestation_for(Audience::ApprovedPublic),
    )
    .unwrap()
    .fixture_urls(x.origin[0].path(), x.origin[1].path());
    // Renewal retires the consent it replaces before the renewed one may
    // stand: the wire refuses a second live consent on one lane, exactly
    // as in the production revoke-then-renew ceremony.
    assert_eq!(
        x.publish(Side::Recipient, Action::RevokeAcknowledgement),
        Ok(Outcome::Published)
    );
    assert_eq!(
        recipient_storage
            .snapshot()
            .unwrap()
            .publish(Action::Acknowledge),
        Ok(Outcome::Published)
    );

    // The acknowledgement answers the standing offer consent, yet the
    // handshake must not complete across the audience mismatch: the
    // already published body stays undeliverable. Read through the
    // approvals that genuinely own each lane in this window — the
    // not-yet-renewed sender and the renewed recipient — or the own-lane
    // consent filter would hide the wire state the assertion is about.
    for progress in [
        x.recorded(Side::Sender, &name),
        recipient_storage
            .snapshot()
            .unwrap()
            .progress(&name)
            .unwrap(),
    ] {
        assert!(!progress.acknowledged, "{progress:?}");
        assert!(progress.open.is_none(), "{progress:?}");
    }

    // The sender's renewal re-offers under the matching public audience;
    // the recipient's re-acknowledgement then completes the handshake and
    // the outstanding body becomes deliverable with no further action.
    let sender_facts = evidence("owner", [7, 8], Audience::ApprovedPublic);
    let sender_approval = Approval::approve_metadata(
        &x.discovery,
        &x.writers[0],
        &sender_facts,
        Side::Sender,
        Audience::ApprovedPublic,
    )
    .unwrap();
    let sender_storage = ExchangeStorage::new(
        &x.git,
        &x.discovery,
        &x.writers[0],
        &sender_facts,
        &sender_approval,
        attestation_for(Audience::ApprovedPublic),
    )
    .unwrap()
    .fixture_urls(x.origin[0].path(), x.origin[1].path());
    assert_eq!(
        x.publish(Side::Sender, Action::WithdrawOffer),
        Ok(Outcome::Published)
    );
    assert_eq!(
        sender_storage.snapshot().unwrap().publish(Action::Offer),
        Ok(Outcome::Published)
    );
    assert_eq!(
        recipient_storage
            .snapshot()
            .unwrap()
            .publish(Action::Acknowledge),
        Ok(Outcome::Published)
    );
    // The withdrawal of the sender's first consent scrubbed the original
    // body from the wire, exactly as in production: after renewal the
    // sender re-publishes it from its outbox, and delivery reopens.
    assert_eq!(
        sender_storage
            .snapshot()
            .unwrap()
            .publish(Action::Send {
                name: &name,
                expected_active: None,
                markdown: "republished body",
                disclosure: Disclosure::ExplicitlyPublic,
            }),
        Ok(Outcome::Published)
    );
    let after = sender_storage
        .snapshot()
        .unwrap()
        .progress(&name)
        .unwrap();
    assert!(after.acknowledged);
    assert!(after.open.is_some());
}

#[test]
fn blind_retirement_of_never_published_consent_stays_off_the_route_tree() {
    let mut x = Fixture::new(Audience::Private);
    // No lanes are ever established: the consent never reaches the wire.
    // Withdrawal publishes only the consent-keyed blind marker — the tree
    // must not gain a route directory that would disclose the cleartext
    // binding to the ref's audience.
    let storage = ExchangeStorage::for_revocation(&x.git, &x.writers[0], &x.approvals[0], x.attestation.clone(), std::time::Instant::now() + std::time::Duration::from_secs(3600))
        .unwrap()
        .fixture_urls(x.origin[0].path(), x.origin[1].path());
    storage
        .snapshot()
        .unwrap()
        .publish_blind_retirement(&mut |cmd| cmd.spawn().map_err(|e| e.to_string()))
        .unwrap();
    let tip = g(
        x.origin[0].path(),
        &["rev-parse", "refs/heads/sdh/req-exchange"],
    );
    let tree = g(
        x.origin[0].path(),
        &["ls-tree", "--name-only", &format!("{tip}:docs/InOutBox/req-exchange")],
    );
    assert_eq!(tree, "blind", "the marker-only tree must not disclose the route binding");
    // A retry of the same withdrawal is idempotent.
    let storage = ExchangeStorage::for_revocation(&x.git, &x.writers[0], &x.approvals[0], x.attestation.clone(), std::time::Instant::now() + std::time::Duration::from_secs(3600))
        .unwrap()
        .fixture_urls(x.origin[0].path(), x.origin[1].path());
    assert_eq!(
        storage
            .snapshot()
            .unwrap()
            .publish_blind_retirement(&mut |cmd| cmd.spawn().map_err(|e| e.to_string())),
        Ok(Outcome::AlreadyCurrent)
    );
    // Stale-copy hold: a still-active copy of the retired approval observes
    // its own consent as retired without any lane ever existing.
    let check = x.storage(Side::Sender);
    let session = check.snapshot().unwrap();
    assert!(session.own_consent_retired());
    assert!(!session.has_own_lane());
    drop(session);
    // A fresh grant is not blocked by the old marker: renewal creates the
    // lane normally, and the ref still validates as a whole.
    x.approvals[0] = Approval::approve_metadata(
        &x.discovery,
        &x.writers[0],
        &x.facts[0],
        Side::Sender,
        Audience::Private,
    )
    .unwrap();
    assert_eq!(
        x.publish(Side::Sender, Action::Offer),
        Ok(Outcome::Published)
    );
    let check = x.storage(Side::Sender);
    let session = check.snapshot().unwrap();
    assert!(session.has_own_lane());
    assert!(!session.own_consent_retired());
    let tip = g(
        x.origin[0].path(),
        &["rev-parse", "refs/heads/sdh/req-exchange"],
    );
    let tree = g(
        x.origin[0].path(),
        &["ls-tree", "--name-only", &format!("{tip}:docs/InOutBox/req-exchange")],
    );
    assert!(tree.lines().any(|name| name == "blind"), "{tree}");
    assert_eq!(tree.lines().count(), 2, "{tree}");
}

#[ignore = "spawns git: slow on Windows; run with --include-ignored (CI does)"]
#[test]
fn blind_retirement_at_the_route_limit_stays_readable() {
    let x = Fixture::new(Audience::Private);
    // Seed the sender ref with exactly the supported number of route
    // directories: the blind namespace must not count against the route
    // limit, or the first retirement at the boundary would publish a ref
    // every subsequent reader rejects.
    let bare = x.origin[0].path();
    let tree = g(bare, &["write-tree"]);
    let root = g(
        bare,
        &[
            "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
            "-c", "commit.gpgsign=false",
            "commit-tree", &tree, "-m", "seed",
        ],
    );
    let mut changes = Vec::new();
    for i in 0..512usize {
        changes.push(git_sync::FileChange {
            rel_path: PathBuf::from(format!(
                "docs/InOutBox/req-exchange/{:064x}/binding.json", i
            )),
            content: Some(git_sync::FileContent::Bytes(b"seed".to_vec())),
        });
    }
    let seeded = git_sync::commit_files_onto_rev(
        &x.git, bare, &root, &changes, "seed routes", "Fixture", "fixture@example.invalid",
    )
    .unwrap()
    .unwrap();
    g(bare, &["update-ref", "refs/heads/sdh/req-exchange", &seeded]);
    // The first blind retirement at the boundary publishes fine...
    let storage = ExchangeStorage::for_revocation(&x.git, &x.writers[0], &x.approvals[0], x.attestation.clone(), std::time::Instant::now() + std::time::Duration::from_secs(3600))
        .unwrap()
        .fixture_urls(x.origin[0].path(), x.origin[1].path());
    storage
        .snapshot()
        .unwrap()
        .publish_blind_retirement(&mut |cmd| cmd.spawn().map_err(|e| e.to_string()))
        .unwrap();
    // ...and the ref still validates for an ordinary reader: routes count
    // against their own limit, the blind namespace against its own.
    let check = x.storage(Side::Sender);
    let session = check.snapshot().unwrap();
    assert!(session.own_consent_retired());
    assert!(!session.has_own_lane());
}

