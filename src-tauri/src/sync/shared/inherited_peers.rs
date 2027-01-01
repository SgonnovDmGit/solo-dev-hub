//! T-000351: InOutBox links of the owner reach the participants. They used to
//! live in every installation's own database, so each participant had to repeat
//! them by hand and notes went nowhere until then.
//!
//! The structure of a shared repository carries a fingerprint per linked pair,
//! never a name: the other side may belong to a project this participant cannot
//! see. Whoever has both repositories recognizes the pair, the rest learn
//! nothing. A public repository publishes none, its names are easy to guess.
use super::*;

const SETTING: &str = "inherited_peer_links";

/// One pair this installation took over from an owner, by local repository ids.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Inherited {
    pair: (i64, i64),
    /// The repositories whose structures still name the pair.
    from: BTreeSet<i64>,
    /// Unlinked here by hand: stays off until the owner links it anew.
    #[serde(default)]
    off: bool,
}

fn fingerprint(a: &str, b: &str) -> String {
    let mut names = [a, b].map(|name| name.trim().to_ascii_lowercase());
    names.sort();
    crate::sync::edit_clocks::value_hash(format!("sdh-peer-link:{}", names.join("\n")).as_bytes())
}

/// The owner's side: pairs of this repository whose other end is shared too.
pub(in crate::sync) fn published(db: &AppDb, repo_id: i64, github: &str) -> Vec<String> {
    if public_hold::is_public(db, github) {
        return Vec::new();
    }
    let mut pairs: Vec<_> = db
        .peers_of_repo(repo_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|peer| {
            db.get_shared_state(peer.id)
                .is_ok_and(|state| state.shared_mode)
        })
        .filter_map(|peer| Some(fingerprint(github, peer.github_name.as_deref()?)))
        .collect();
    pairs.sort();
    pairs.dedup();
    pairs
}

fn load(db: &AppDb) -> Vec<Inherited> {
    db.get_setting(SETTING)
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

fn store(db: &AppDb, known: &[Inherited]) -> Result<(), String> {
    let json = serde_json::to_string(known).map_err(|e| e.to_string())?;
    db.set_setting(SETTING, &json).map_err(|e| e.to_string())
}

/// The participant's side, for a trusted structure of `repo_id`. A link made by
/// hand is never taken over, so the owner can only remove what the owner gave.
pub(super) fn apply(db: &AppDb, repo_id: i64, s: &ProjectStructure) -> Result<(), String> {
    let repos = db.list_all_repos().map_err(|e| e.to_string())?;
    let name = |id: i64| {
        repos
            .iter()
            .find(|repo| repo.id == id)
            .and_then(|repo| repo.github_name.as_deref())
    };
    let Some(own) = name(repo_id) else {
        return Ok(());
    };
    let named: BTreeSet<(i64, i64)> = repos
        .iter()
        .filter(|repo| repo.id != repo_id)
        .filter(|repo| {
            repo.github_name
                .as_deref()
                .is_some_and(|peer| s.peers.contains(&fingerprint(own, peer)))
        })
        .map(|repo| (repo_id.min(repo.id), repo_id.max(repo.id)))
        .collect();
    let mut known = load(db);
    let before = known.clone();
    let linked: BTreeSet<(i64, i64)> = db
        .list_peer_links()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|link| (link.repo_a_id, link.repo_b_id))
        .collect();
    known.retain_mut(|item| {
        // Ids are never reused, a removed repository ends its pairs.
        if name(item.pair.0).is_none() || name(item.pair.1).is_none() {
            return false;
        }
        if named.contains(&item.pair) {
            item.from.insert(repo_id);
        } else {
            item.from.remove(&repo_id);
        }
        // Unlinked by hand since the last pass.
        item.off |= !linked.contains(&item.pair);
        true
    });
    for pair in named {
        if linked.contains(&pair) || known.iter().any(|item| item.pair == pair) {
            continue;
        }
        // Roles can differ here: then this is no pair of equals (yet).
        if db.add_peer_link(pair.0, pair.1).is_ok() {
            known.push(Inherited {
                pair,
                from: BTreeSet::from([repo_id]),
                off: false,
            });
        }
    }
    for item in known
        .iter()
        .filter(|item| item.from.is_empty() && !item.off)
    {
        db.remove_peer_link(item.pair.0, item.pair.1)
            .map_err(|e| e.to_string())?;
    }
    known.retain(|item| !item.from.is_empty());
    if known != before {
        store(db, &known)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Side {
        db: AppDb,
        ids: Vec<i64>,
    }

    fn side(names: &[(&str, &str)]) -> Side {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        let project = db.create_project("P", None, "standard").unwrap().id;
        let ids = names
            .iter()
            .map(|(name, role)| {
                let id = db
                    .upsert_repository(name, None, None, None, None, None)
                    .unwrap()
                    .id;
                db.assign_repository(id, Some(project), Some(role)).unwrap();
                id
            })
            .collect();
        Side { db, ids }
    }

    fn structure(owner: &Side, at: usize) -> ProjectStructure {
        let github = owner.db.get_repository(owner.ids[at]).unwrap().github_name;
        ProjectStructure {
            format: ss::STRUCTURE_FORMAT,
            project: ss::StructProject {
                name: "P".into(),
                project_type: "standard".into(),
            },
            main: ss::StructMain {
                login: "me".into(),
                dev_branch: "dev".into(),
            },
            repos: Vec::new(),
            microservices: Vec::new(),
            participants: Vec::new(),
            topology: None,
            former: Vec::new(),
            public_ok: false,
            peers: published(&owner.db, owner.ids[at], &github.unwrap()),
        }
    }

    fn links(side: &Side) -> Vec<(i64, i64)> {
        let links = side.db.list_peer_links().unwrap();
        links.iter().map(|l| (l.repo_a_id, l.repo_b_id)).collect()
    }

    const NAMES: [(&str, &str); 3] = [("me/a", "client"), ("me/b", "client"), ("me/c", "client")];

    #[test]
    fn a_link_follows_the_owner_and_never_names_the_other_side() {
        let owner = side(&NAMES);
        for id in &owner.ids {
            owner.db.set_shared_mode(*id, true).unwrap();
        }
        // Another order of ids: the pair is recognized by name.
        let helper = side(&[("Me/B", "client"), ("me/x", "client"), ("me/a", "client")]);
        let [b, x, a] = helper.ids[..] else { panic!() };
        helper.db.add_peer_link(x, a).unwrap();
        owner.db.add_peer_link(owner.ids[0], owner.ids[1]).unwrap();
        owner.db.add_peer_link(owner.ids[0], owner.ids[2]).unwrap();

        let from_a = structure(&owner, 0);
        assert_eq!(from_a.peers.len(), 2);
        let text = ss::serialize_structure(&from_a);
        assert!(!text.contains("me/b") && !text.contains("me/c"), "{text}");
        apply(&helper.db, a, &from_a).unwrap();
        apply(&helper.db, b, &structure(&owner, 1)).unwrap();
        let both = BTreeSet::from([(b, a), (x, a)]);
        assert_eq!(BTreeSet::from_iter(links(&helper)), both);

        // The owner unlinks: gone once neither structure names the pair.
        owner
            .db
            .remove_peer_link(owner.ids[0], owner.ids[1])
            .unwrap();
        apply(&helper.db, a, &structure(&owner, 0)).unwrap();
        assert_eq!(BTreeSet::from_iter(links(&helper)), both);
        apply(&helper.db, b, &structure(&owner, 1)).unwrap();
        assert_eq!(links(&helper), [(x, a)], "the hand made link stays");
    }

    #[test]
    fn a_link_removed_by_hand_stays_off_until_the_owner_links_it_again() {
        let owner = side(&NAMES[..2]);
        for id in &owner.ids {
            owner.db.set_shared_mode(*id, true).unwrap();
        }
        let helper = side(&NAMES[..2]);
        let link = || owner.db.add_peer_link(owner.ids[0], owner.ids[1]).unwrap();
        let pull = || apply(&helper.db, helper.ids[0], &structure(&owner, 0)).unwrap();
        link();
        pull();
        assert_eq!(links(&helper).len(), 1);
        helper
            .db
            .remove_peer_link(helper.ids[0], helper.ids[1])
            .unwrap();
        pull();
        pull();
        assert!(links(&helper).is_empty());
        owner
            .db
            .remove_peer_link(owner.ids[0], owner.ids[1])
            .unwrap();
        pull();
        link();
        pull();
        assert_eq!(links(&helper).len(), 1);
    }

    #[test]
    fn only_shared_private_pairs_of_equals_travel() {
        let owner = side(&NAMES);
        owner.db.set_shared_mode(owner.ids[0], true).unwrap();
        owner.db.add_peer_link(owner.ids[0], owner.ids[1]).unwrap();
        assert!(structure(&owner, 0).peers.is_empty(), "b is not shared");
        assert!(!ss::serialize_structure(&structure(&owner, 0)).contains("peers"));
        owner.db.set_shared_mode(owner.ids[1], true).unwrap();
        let helper = side(&[("me/a", "client"), ("me/b", "server")]);
        apply(&helper.db, helper.ids[0], &structure(&owner, 0)).unwrap();
        assert!(links(&helper).is_empty(), "not equals here");
        public_hold::allow(&owner.db, "me/a").unwrap();
        assert!(structure(&owner, 0).peers.is_empty());
    }
}
