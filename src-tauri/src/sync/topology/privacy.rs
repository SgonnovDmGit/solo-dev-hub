//! Publication evidence. Git read access and repository visibility alone
//! never prove that two different private repositories have the same readers.
use super::{Identity, Payload};
use crate::db::AppDb;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

const FRESH: Duration = Duration::from_secs(90);
const RETRY: Duration = Duration::from_secs(300);
const CONSENT_PREFIX: &str = "topology_private_anchor_consent.v1.";

pub(crate) fn is_consent_setting(key: &str) -> bool {
    key.starts_with(CONSENT_PREFIX)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepoIdentity {
    pub full_name: String,
    pub github_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Scope {
    pub identity: Identity,
    pub project_id: i64,
    pub destination: String,
    pub branch: String,
    pub exact_graph: Payload,
    pub repos: Vec<RepoIdentity>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct EvidenceRequest {
    pub(super) request_id: Uuid,
    pub(super) account: String,
    pub(super) project_id: i64,
    pub(super) destination: String,
    pub(super) repos: Vec<RepoIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) private_anchor_review: Option<PrivateAnchorReview>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct PrivateAnchorReview {
    branch: String,
    non_public_repos: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Evidence {
    pub account: Option<Account>,
    pub repos: Vec<RepoFact>,
    #[serde(default)]
    pub approve_private_anchor: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Account {
    pub login: String,
    pub id: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Visibility {
    Public,
    Private,
    Internal,
    Unknown,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RepoFact {
    pub full_name: String,
    pub github_id: i64,
    pub can_administer: bool,
    pub visibility: Visibility,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PublicationStatus {
    Checking,
    Unknown,
    WiderAudience,
    ApprovalRequired,
}

struct Consent {
    fingerprint: String,
    review: PrivateAnchorReview,
}

enum Proof {
    Pending,
    Review(Consent),
    Settled(Result<(), PublicationStatus>),
}

struct Item {
    request_id: Uuid,
    scope: Scope,
    issued: Instant,
    proof: Proof,
}

impl Item {
    fn start(scope: Scope) -> Self {
        Self {
            request_id: Uuid::new_v4(),
            scope,
            issued: Instant::now(),
            proof: Proof::Pending,
        }
    }

    fn expired(&self) -> bool {
        let ttl = match self.proof {
            Proof::Settled(Err(_)) => RETRY,
            _ => FRESH,
        };
        self.issued.elapsed() >= ttl
    }

    fn status(&self) -> Result<(), PublicationStatus> {
        match self.proof {
            _ if self.expired() => Err(PublicationStatus::Checking),
            Proof::Pending => Err(PublicationStatus::Checking),
            Proof::Review(_) => Err(PublicationStatus::ApprovalRequired),
            Proof::Settled(result) => result,
        }
    }
}

#[derive(Default)]
pub(crate) struct Privacy(Mutex<HashMap<i64, Item>>);

impl Privacy {
    pub(super) fn check(&self, repo_id: i64, scope: Scope) -> Result<(), PublicationStatus> {
        let mut pending = self.0.lock().unwrap();
        let item = pending
            .entry(repo_id)
            .or_insert_with(|| Item::start(scope.clone()));
        if item.scope != scope || item.expired() {
            *item = Item::start(scope);
        }
        item.status()
    }

    /// The repository whose publication waits for this answer.
    pub fn repo_of(&self, request_id: Uuid) -> Option<i64> {
        let items = self.0.lock().unwrap();
        let (id, _) = items.iter().find(|(_, i)| i.request_id == request_id)?;
        Some(*id)
    }

    pub fn clear_repo(&self, repo_id: i64) {
        self.0.lock().unwrap().remove(&repo_id);
    }

    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    pub fn requests(&self, login: &str) -> Vec<EvidenceRequest> {
        let items = self.0.lock().unwrap();
        let mut requests: Vec<_> = items
            .values()
            .filter(|item| {
                item.scope.identity.owner == login
                    && !matches!(item.proof, Proof::Settled(_))
                    && !item.expired()
            })
            .map(|item| EvidenceRequest {
                request_id: item.request_id,
                account: item.scope.identity.owner.clone(),
                project_id: item.scope.project_id,
                destination: item.scope.destination.clone(),
                repos: item.scope.repos.clone(),
                private_anchor_review: match &item.proof {
                    Proof::Review(consent) => Some(consent.review.clone()),
                    _ => None,
                },
            })
            .collect();
        requests.sort_by_key(|r| (r.project_id, r.destination.clone()));
        requests
    }

    pub fn accept(&self, db: &AppDb, login: &str, request_id: Uuid, facts: Evidence) -> bool {
        let mut items = self.0.lock().unwrap();
        let Some(item) = items
            .values_mut()
            .find(|item| item.request_id == request_id && item.scope.identity.owner == login)
        else {
            return false;
        };
        if item.expired() {
            return false;
        }
        let key = format!(
            "{CONSENT_PREFIX}{}",
            item.scope.identity.pointer.project_uuid
        );
        match &item.proof {
            Proof::Pending if !facts.approve_private_anchor => {
                item.proof = match verify(&item.scope, &facts) {
                    Ok(None) => Proof::Settled(Ok(())),
                    Ok(Some(consent))
                        if db.get_setting(&key).ok().flatten().as_deref()
                            == Some(consent.fingerprint.as_str()) =>
                    {
                        Proof::Settled(Ok(()))
                    }
                    Ok(Some(consent)) => {
                        // The explicit confirmation has its own nonce. It requires
                        // a fresh, matching authenticated observation of what was shown.
                        item.request_id = Uuid::new_v4();
                        item.issued = Instant::now();
                        Proof::Review(consent)
                    }
                    Err(reason) => Proof::Settled(Err(reason)),
                };
            }
            Proof::Review(shown) if facts.approve_private_anchor => {
                let Ok(Some(actual)) = verify(&item.scope, &facts) else {
                    *item = Item::start(item.scope.clone());
                    return false;
                };
                if actual.fingerprint != shown.fingerprint {
                    *item = Item::start(item.scope.clone());
                    return false;
                }
                if db.set_setting(&key, &actual.fingerprint).is_err() {
                    return false;
                }
                item.proof = Proof::Settled(Ok(()));
            }
            _ => return false,
        }
        // For a passing result, freshness starts at nonce issuance, not submission.
        item.status().is_ok()
    }

    pub fn status(
        &self,
        repo_id: Option<i64>,
        project_id: Option<i64>,
        login: &str,
    ) -> Option<PublicationStatus> {
        let items = self.0.lock().unwrap();
        items
            .iter()
            .filter(|(id, item)| {
                item.scope.identity.owner == login
                    && (repo_id == Some(**id)
                        || (repo_id.is_none() && project_id == Some(item.scope.project_id)))
            })
            .filter_map(|(_, item)| item.status().err())
            .max_by_key(|s| match s {
                PublicationStatus::Checking => 0,
                PublicationStatus::Unknown => 1,
                PublicationStatus::WiderAudience => 2,
                PublicationStatus::ApprovalRequired => 3,
            })
    }
}

fn verify(scope: &Scope, evidence: &Evidence) -> Result<Option<Consent>, PublicationStatus> {
    use PublicationStatus::{Unknown, WiderAudience};
    let who = evidence.account.as_ref().ok_or(Unknown)?;
    if who.id <= 0 || !who.login.eq_ignore_ascii_case(&scope.identity.owner) {
        return Err(Unknown);
    }
    let mut by_name = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for fact in &evidence.repos {
        if fact.github_id <= 0
            || !ids.insert(fact.github_id)
            || by_name
                .insert(fact.full_name.to_ascii_lowercase(), fact)
                .is_some()
        {
            return Err(Unknown);
        }
    }
    if by_name.len() != scope.repos.len() {
        return Err(Unknown);
    }
    let destination = *by_name.get(&scope.destination).ok_or(Unknown)?;
    let anchor = *by_name.get(&scope.identity.pointer.anchor).ok_or(Unknown)?;
    if !destination.can_administer || !anchor.can_administer {
        return Err(Unknown);
    }
    for repo in &scope.repos {
        let fact = *by_name.get(&repo.full_name).ok_or(Unknown)?;
        if repo.github_id.is_some_and(|id| id != fact.github_id)
            || fact.visibility == Visibility::Unknown
        {
            return Err(Unknown);
        }
    }
    let other_non_public: Vec<_> = by_name
        .iter()
        .filter(|(_, fact)| {
            fact.github_id != destination.github_id && fact.visibility != Visibility::Public
        })
        .collect();
    if destination.visibility == Visibility::Internal {
        return Err(Unknown);
    }
    if other_non_public.is_empty() {
        return Ok(None);
    }
    if destination.visibility == Visibility::Public {
        return Err(WiderAudience);
    }
    // Every fact is known here: a private sibling is not a permitted audience.
    if destination.visibility == Visibility::Private
        && scope.destination != scope.identity.pointer.anchor
        && other_non_public
            .iter()
            .all(|(_, fact)| fact.visibility == Visibility::Private)
    {
        return Err(WiderAudience);
    }
    // No ACL equivalence is inferred. Consent addresses only readers of the
    // canonical private anchor, never another recipient or an internal graph.
    if destination.visibility != Visibility::Private
        || scope.destination != scope.identity.pointer.anchor
        || scope.branch != scope.identity.pointer.dev_ref
        || other_non_public
            .iter()
            .any(|(_, fact)| fact.visibility != Visibility::Private)
    {
        return Err(Unknown);
    }
    let repositories: Vec<_> = by_name
        .iter()
        .map(|(name, fact)| (name, fact.github_id, fact.visibility))
        .collect();
    let bytes = serde_json::to_vec(&(scope, who.id, repositories)).map_err(|_| Unknown)?;
    Ok(Some(Consent {
        fingerprint: format!("{:x}", Sha256::digest(bytes)),
        review: PrivateAnchorReview {
            branch: scope.branch.clone(),
            non_public_repos: other_non_public
                .into_iter()
                .map(|(name, _)| name.clone())
                .collect(),
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::topology::{Part, Pointer};

    fn scope() -> Scope {
        let uuid = Uuid::new_v4();
        Scope {
            identity: Identity {
                owner: "owner".into(),
                pointer: Pointer {
                    format: 1,
                    project_uuid: uuid,
                    anchor: "owner/api".into(),
                    dev_ref: "dev".into(),
                },
            },
            project_id: 42,
            destination: "owner/api".into(),
            branch: "dev".into(),
            exact_graph: Payload {
                format: 1,
                project_uuid: uuid,
                name: "Project".into(),
                project_type: "standard".into(),
                parts: vec![Part {
                    github: "owner/web".into(),
                    role: "client".into(),
                }],
                connections: vec![],
                routes: vec![],
                handover: None,
            },
            repos: vec![
                RepoIdentity {
                    full_name: "owner/api".into(),
                    github_id: Some(2),
                },
                RepoIdentity {
                    full_name: "owner/web".into(),
                    github_id: Some(3),
                },
            ],
        }
    }

    fn facts(dst: Visibility, src: Visibility) -> Evidence {
        Evidence {
            account: Some(Account {
                login: "Owner".into(),
                id: 1,
            }),
            repos: [("Owner/Api", 2, dst), ("Owner/Web", 3, src)]
                .into_iter()
                .map(|(slug, id, visibility)| RepoFact {
                    full_name: slug.into(),
                    github_id: id,
                    can_administer: true,
                    visibility,
                })
                .collect(),
            approve_private_anchor: false,
        }
    }

    #[test]
    fn only_proved_audience_can_receive_metadata() {
        use PublicationStatus::{Unknown, WiderAudience};
        use Visibility::{Internal, Private, Public, Unknown as Unverified};
        let scope = scope();
        assert!(matches!(verify(&scope, &facts(Public, Public)), Ok(None)));
        assert!(matches!(verify(&scope, &facts(Private, Public)), Ok(None)));
        assert!(matches!(
            verify(&scope, &facts(Private, Private)),
            Ok(Some(_))
        ));
        assert!(matches!(
            verify(&scope, &facts(Public, Private)),
            Err(WiderAudience)
        ));
        for (dest, source) in [
            (Private, Internal),
            (Internal, Private),
            (Unverified, Private),
            (Private, Unverified),
        ] {
            assert!(matches!(verify(&scope, &facts(dest, source)), Err(Unknown)));
        }
        let mut sibling = scope.clone();
        sibling.destination = "owner/web".into();
        assert!(matches!(
            verify(&sibling, &facts(Private, Private)),
            Err(WiderAudience)
        ));
        assert!(matches!(
            verify(&sibling, &facts(Private, Public)),
            Err(WiderAudience)
        ));
        let mut unmatched = facts(Private, Public);
        unmatched.repos[0].can_administer = false;
        assert!(matches!(verify(&scope, &unmatched), Err(Unknown)));
        let mut redirected = facts(Public, Public);
        redirected.repos[1].github_id = 30;
        assert!(matches!(verify(&scope, &redirected), Err(Unknown)));
        redirected.repos[1].full_name = "other/web".into();
        assert!(matches!(verify(&scope, &redirected), Err(Unknown)));
    }

    #[test]
    fn proof_expires_and_does_not_survive_account_or_exact_graph_changes() {
        use PublicationStatus::Checking;
        let db = AppDb::new(":memory:".into()).unwrap();
        let privacy = Privacy::default();
        let scope = scope();
        assert_eq!(privacy.check(1, scope.clone()), Err(Checking));
        let id = privacy.requests("owner")[0].request_id;
        assert!(!privacy.accept(
            &db,
            "wrong-owner",
            id,
            facts(Visibility::Public, Visibility::Public)
        ));
        assert!(privacy.accept(
            &db,
            "owner",
            id,
            facts(Visibility::Public, Visibility::Public)
        ));
        assert_eq!(privacy.check(1, scope.clone()), Ok(()));
        privacy.0.lock().unwrap().get_mut(&1).unwrap().issued = Instant::now() - FRESH;
        assert_eq!(privacy.check(1, scope.clone()), Err(Checking));
        let pending = privacy.requests("owner")[0].request_id;
        let mut changed = scope;
        changed.exact_graph.parts[0].role = "test_client".into();
        assert_eq!(privacy.check(1, changed), Err(Checking));
        assert!(!privacy.accept(
            &db,
            "owner",
            pending,
            facts(Visibility::Public, Visibility::Public)
        ));
    }

    #[test]
    fn private_approval_requires_a_fresh_matching_review_and_does_not_follow_scope_changes() {
        use PublicationStatus::{ApprovalRequired, Checking};
        use Visibility::Private;
        let db = AppDb::new(":memory:".into()).unwrap();
        let privacy = Privacy::default();
        let mut scope = scope();
        scope.repos[1].github_id = None; // still pinned to the authenticated ID
        let pending = || privacy.requests("owner").pop().unwrap();
        let fresh = || facts(Private, Private);
        let confirmed = || Evidence {
            approve_private_anchor: true,
            ..fresh()
        };
        let start_review = || {
            assert!(!privacy.accept(&db, "owner", pending().request_id, fresh()));
            let reviewed = pending();
            let shown = reviewed.private_anchor_review.as_ref().unwrap();
            assert_eq!(shown.non_public_repos, ["owner/web"]);
            assert_eq!(reviewed.destination, "owner/api");
            assert_eq!(shown.branch, "dev");
            reviewed.request_id
        };
        assert_eq!(privacy.check(1, scope.clone()), Err(Checking));
        let automatic = pending().request_id;
        assert!(!privacy.accept(&db, "owner", automatic, confirmed()));
        let review = start_review();
        assert_ne!(automatic, review);
        assert!(!privacy.accept(&db, "owner", review, fresh()));
        assert_eq!(privacy.check(1, scope.clone()), Err(ApprovalRequired));
        let mut changed_id = confirmed();
        changed_id.account.as_mut().unwrap().id = 17; // same login is insufficient
        assert!(!privacy.accept(&db, "owner", review, changed_id));
        assert_eq!(privacy.check(1, scope.clone()), Err(Checking));
        assert!(!privacy.accept(&db, "owner", review, confirmed()));
        let review = start_review();
        assert!(privacy.accept(&db, "owner", review, confirmed()));

        privacy.clear();
        assert_eq!(privacy.check(1, scope.clone()), Err(Checking));
        assert!(privacy.accept(&db, "owner", pending().request_id, fresh()));
        assert_eq!(privacy.check(1, scope.clone()), Ok(()));

        privacy.clear();
        assert_eq!(privacy.check(1, scope.clone()), Err(Checking));
        let mut changed_repo = fresh();
        changed_repo.repos[1].github_id += 10;
        assert!(!privacy.accept(&db, "owner", pending().request_id, changed_repo));
        assert_eq!(privacy.check(1, scope.clone()), Err(ApprovalRequired));

        let mut new_graph = scope;
        new_graph.exact_graph.parts[0].role = "test_client".into();
        assert_eq!(privacy.check(1, new_graph.clone()), Err(Checking));
        assert!(!privacy.accept(&db, "owner", pending().request_id, fresh()));
        assert_eq!(privacy.check(1, new_graph), Err(ApprovalRequired));
    }
}
