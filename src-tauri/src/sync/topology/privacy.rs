//! Publication evidence. Git read access and repository visibility alone
//! never establish the audience of a private repository.
use super::{Identity, Payload};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

const FRESH: Duration = Duration::from_secs(90);
const RETRY: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepoIdentity {
    pub full_name: String,
    pub github_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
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
    request_id: Uuid,
    account: String,
    project_id: i64,
    destination: String,
    repos: Vec<RepoIdentity>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Evidence {
    pub account: Option<Account>,
    pub repos: Vec<RepoFact>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Account {
    pub login: String,
    pub id: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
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
}

struct Item {
    request_id: Uuid,
    scope: Scope,
    issued: Instant,
    proof: Option<(Instant, Result<(), PublicationStatus>)>,
}

#[derive(Default)]
pub(crate) struct Privacy(Mutex<HashMap<i64, Item>>);

impl Privacy {
    pub(super) fn check(&self, repo_id: i64, scope: Scope) -> Result<(), PublicationStatus> {
        let mut pending = self.0.lock().unwrap();
        let now = Instant::now();
        let new = || Item {
            request_id: Uuid::new_v4(),
            scope: scope.clone(),
            issued: now,
            proof: None,
        };
        let item = pending.entry(repo_id).or_insert_with(new);
        if item.scope != scope || item.proof.is_none() && now.duration_since(item.issued) >= FRESH {
            *item = new();
        }
        if let Some((observed, result)) = item.proof {
            let lifetime = if result.is_ok() { FRESH } else { RETRY };
            if now.duration_since(observed) < lifetime {
                return result;
            }
            *item = new();
        }
        Err(PublicationStatus::Checking)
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
                    && item.proof.is_none()
                    && item.issued.elapsed() < FRESH
            })
            .map(|item| EvidenceRequest {
                request_id: item.request_id,
                account: item.scope.identity.owner.clone(),
                project_id: item.scope.project_id,
                destination: item.scope.destination.clone(),
                repos: item.scope.repos.clone(),
            })
            .collect();
        requests.sort_by_key(|r| (r.project_id, r.destination.clone()));
        requests
    }

    pub fn accept(&self, login: &str, request_id: Uuid, facts: Evidence) -> bool {
        let mut items = self.0.lock().unwrap();
        let Some(item) = items
            .values_mut()
            .find(|item| item.request_id == request_id && item.scope.identity.owner == login)
        else {
            return false;
        };
        if item.proof.is_some() || item.issued.elapsed() >= FRESH {
            return false;
        }
        let result = verify(&item.scope, &facts);
        // Use the issue time as the earliest time at which evidence could
        // have been observed by the front end, not the time it was submitted.
        item.proof = Some((item.issued, result));
        result.is_ok()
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
            .filter_map(|(_, item)| match item.proof {
                Some((at, Ok(()))) if at.elapsed() < FRESH => None,
                Some((at, Err(reason))) if at.elapsed() < RETRY => Some(reason),
                _ => Some(PublicationStatus::Checking),
            })
            .max_by_key(|s| match s {
                PublicationStatus::Checking => 0,
                PublicationStatus::Unknown => 1,
                PublicationStatus::WiderAudience => 2,
            })
    }
}

impl PublicationStatus {
    pub fn message(self) -> &'static str {
        match self {
            Self::Checking => "waiting for GitHub topology audience verification",
            Self::Unknown => "GitHub topology audiences could not be verified",
            Self::WiderAudience => "topology would disclose metadata to a wider GitHub audience",
        }
    }
}

fn verify(scope: &Scope, evidence: &Evidence) -> Result<(), PublicationStatus> {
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
        if fact.github_id == destination.github_id || fact.visibility == Visibility::Public {
            continue;
        }
        if destination.visibility == Visibility::Public {
            return Err(WiderAudience);
        }
        // Only identical repo ID proves an identical private audience here.
        // A personal repo's accepted collaborators are not every reader:
        // deploy keys and GitHub App installations can be repo-specific.
        // The current PAT flow cannot inventory every such principal.
        return Err(Unknown);
    }
    // An internal destination may have an organization/enterprise audience
    // that this proof is not equipped to compare.
    if destination.visibility == Visibility::Internal {
        return Err(Unknown);
    }
    Ok(())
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
        }
    }

    #[test]
    fn only_proved_audience_can_receive_metadata() {
        use PublicationStatus::{Unknown, WiderAudience};
        use Visibility::{Internal, Private, Public};
        let scope = scope();
        assert_eq!(verify(&scope, &facts(Public, Public)), Ok(()));
        assert_eq!(verify(&scope, &facts(Private, Public)), Ok(()));
        assert_eq!(verify(&scope, &facts(Private, Private)), Err(Unknown));
        assert_eq!(verify(&scope, &facts(Public, Private)), Err(WiderAudience));
        assert_eq!(verify(&scope, &facts(Private, Internal)), Err(Unknown));
        let mut unmatched = facts(Private, Public);
        unmatched.repos[0].can_administer = false;
        assert_eq!(verify(&scope, &unmatched), Err(Unknown));
        let mut redirected = facts(Public, Public);
        redirected.repos[1].github_id = 30;
        assert_eq!(verify(&scope, &redirected), Err(Unknown));
        redirected.repos[1].full_name = "other/web".into();
        assert_eq!(verify(&scope, &redirected), Err(Unknown));
    }

    #[test]
    fn proof_expires_and_does_not_survive_account_or_exact_graph_changes() {
        use PublicationStatus::Checking;
        let privacy = Privacy::default();
        let scope = scope();
        assert_eq!(privacy.check(1, scope.clone()), Err(Checking));
        let id = privacy.requests("owner")[0].request_id;
        assert!(!privacy.accept(
            "wrong-owner",
            id,
            facts(Visibility::Public, Visibility::Public)
        ));
        assert!(privacy.accept("owner", id, facts(Visibility::Public, Visibility::Public)));
        assert_eq!(privacy.check(1, scope.clone()), Ok(()));
        privacy.0.lock().unwrap().get_mut(&1).unwrap().proof =
            Some((Instant::now() - FRESH, Ok(())));
        assert_eq!(privacy.check(1, scope.clone()), Err(Checking));
        let pending = privacy.requests("owner")[0].request_id;
        let mut changed = scope;
        changed.exact_graph.parts[0].role = "test_client".into();
        assert_eq!(privacy.check(1, changed), Err(Checking));
        assert!(!privacy.accept(
            "owner",
            pending,
            facts(Visibility::Public, Visibility::Public)
        ));
    }
}
