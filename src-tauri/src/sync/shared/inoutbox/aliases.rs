//! Resolve addresses, not files. Git history is verified under the original
//! name (including the journal and the response's introduction); only then
//! can a document be viewed through the current lane.

use super::*;
use crate::sync::{requirements::local_legacy_dirs, topology::remote_req};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Plan {
    // Include the endpoint identity in Binding::read's second comparison:
    // a replacement peer can have the very same directory name.
    peers: BTreeMap<i64, String>,
    dirs: BTreeMap<String, String>,
    blocked: BTreeSet<String>,
    remote: BTreeSet<String>,
}

fn address(name: &str) -> bool {
    !name.contains(['/', '[', ']']) && safe(&format!("{DIR}/inbox/{name}/probe"))
}

fn lane(kind: &str, name: &str) -> String {
    format!("{DIR}/{kind}/{name}")
}

impl Plan {
    pub(super) fn allows(&self, name: &str) -> bool {
        !self.blocked.contains(&name.to_lowercase())
    }

    pub(super) fn read(db: &AppDb, host: &Repository) -> Result<Self, String> {
        let vertical = db
            .vertical_inoutbox_neighbors(host.id)
            .map_err(|e| e.to_string())?;
        let peers = db
            .explicit_peers_of_repo(host.id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|id| db.get_repository(id))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let mut plan = Self::default();
        if vertical.is_empty() && peers.is_empty() {
            return Ok(plan);
        }
        let mut history = db.list_all_renames().map_err(|e| e.to_string())?;
        history.sort_by_key(|r| std::cmp::Reverse(r.id));
        let mut owners = BTreeMap::<String, BTreeSet<i64>>::new();
        for peer in vertical.iter().chain(&peers) {
            let name = peer.canonical_folder_name();
            owners
                .entry(name.to_lowercase())
                .or_default()
                .insert(peer.id);
            plan.peers.insert(peer.id, name);
        }
        for r in &history {
            if plan.peers.contains_key(&r.repository_id) {
                for name in [&r.old_canonical, &r.new_canonical] {
                    owners
                        .entry(name.to_lowercase())
                        .or_default()
                        .insert(r.repository_id);
                }
            }
        }
        let occupied = db.list_all_repos().map_err(|e| e.to_string())?;
        let parents: BTreeSet<_> = match host.project_id {
            Some(id) => db
                .list_parents_of_microservice(id)
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|p| p.id)
                .collect(),
            None => BTreeSet::new(),
        };
        let servers = vertical
            .iter()
            .filter(|p| p.project_id == host.project_id && p.role.as_deref() == Some("server"))
            .count();
        let mut children = BTreeSet::new();
        if let Some(id) = host.project_id {
            children.extend(
                db.list_project_microservices(id)
                    .map_err(|e| e.to_string())?,
            );
            children.extend(db.list_connected_codices(id).map_err(|e| e.to_string())?);
        }
        for peer in vertical.iter().chain(&peers) {
            let name = peer.canonical_folder_name();
            let unique = |n: &str| {
                owners
                    .get(&n.to_lowercase())
                    .is_some_and(|ids| ids.len() == 1)
            };
            if !address(&host.canonical_folder_name()) || !address(&name) || !unique(&name) {
                plan.blocked.insert(name.to_lowercase());
                continue;
            }
            if peer.local_path.is_none() || peer.local_path == host.local_path {
                continue;
            }
            let remote = remote_req::assigned(db, host, peer);
            if remote {
                plan.remote.insert(name.clone());
            }
            // Walk backwards from the live identity, never from a slug
            // found in Git. Stop at a gap, cycle, or reused address.
            let mut names = vec![name.clone()];
            for r in history.iter().filter(|r| r.repository_id == peer.id) {
                let old = &r.old_canonical;
                if names.last() != Some(&r.new_canonical)
                    || !address(old)
                    || !unique(old)
                    || names.contains(old)
                    || occupied.iter().any(|p| {
                        p.id != peer.id
                            && p.canonical_folder_name().to_lowercase() == old.to_lowercase()
                    })
                {
                    break;
                }
                for kind in ["inbox", "outbox", "pact"] {
                    plan.dirs.insert(lane(kind, old), lane(kind, &name));
                }
                names.push(old.clone());
            }
            if remote || !vertical.iter().any(|p| p.id == peer.id) {
                continue;
            }
            // Roles alone cannot distinguish a parent from a service (or
            // two explicitly linked servers). Only the directed edge can.
            let sending = if host.project_id == peer.project_id {
                if host.role.as_deref() != Some("server") && servers != 1 {
                    continue;
                }
                peer.role.as_deref() == Some("server")
            } else {
                let Some(id) = peer.project_id else { continue };
                match (children.contains(&id), parents.contains(&id)) {
                    (true, false) => true,
                    (false, true) => false,
                    _ => continue,
                }
            };
            let (sender, recipient) = if sending { (host, peer) } else { (peer, host) };
            let Some((src, dst)) = local_legacy_dirs(sender, recipient) else {
                continue;
            };
            let (dir, kind) = if sending {
                (src, "outbox")
            } else {
                (dst, "inbox")
            };
            let rel = dir
                .strip_prefix(host.local_path.as_deref().ok_or("missing host root")?)
                .map_err(|_| "invalid legacy address")?;
            let rel = rel
                .to_str()
                .ok_or("invalid legacy address")?
                .replace('\\', "/");
            let target = lane(kind, &name);
            if rel == "docs/backend-requirements" {
                plan.dirs.insert(rel, target);
            } else if let Some(parent) = rel.strip_suffix(&format!("/{name}")) {
                for n in names {
                    plan.dirs.insert(format!("{parent}/{n}"), target.clone());
                }
            }
        }
        Ok(plan)
    }

    pub(super) fn scope(&self) -> Vec<String> {
        std::iter::once(DIR.to_owned())
            .chain(self.dirs.keys().filter(|p| !p.starts_with(DIR)).cloned())
            .collect()
    }
}

pub(super) fn legacy_req(path: &str) -> bool {
    let Some((dir, file)) = path.rsplit_once('/') else {
        return false;
    };
    (dir == "docs/backend-requirements"
        || matches!(
            dir.rsplit_once('/'),
            Some((
                "docs/client-requirements"
                    | "docs/server-requirements"
                    | "docs/microservice-requirements",
                _
            ))
        ))
        && crate::sync::peer_channels::remote_req_artifact(file)
}

/// `ls-tree -r docs/client-requirements/name` cannot reveal a symlink in
/// place of `client-requirements` on a different participant's branch.
pub(super) fn check_parents(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    scope: &[String],
    held: &mut BTreeSet<String>,
) -> Result<(), String> {
    let parents: BTreeSet<_> = scope
        .iter()
        .filter_map(|p| p.rsplit_once('/').map(|(parent, _)| parent))
        .filter(|p| *p != "docs")
        .map(str::to_owned)
        .collect();
    if parents.is_empty() {
        return Ok(());
    }
    let listing = git_bytes(git, root, &["ls-tree", "-z", tip], &Vec::from_iter(parents))?;
    for row in std::str::from_utf8(&listing)
        .map_err(|_| "invalid legacy parent")?
        .split_terminator('\0')
    {
        if !row.starts_with("040000 tree ") {
            let (_, path) = row.split_once('\t').ok_or("invalid legacy parent")?;
            held.insert(path.to_owned());
        }
    }
    Ok(())
}

fn marker(path: &str) -> bool {
    path.ends_with(".impl.md") || path.ends_with(".done.md") || path.contains(".ack/")
}

/// A physical deletion is not a deletion of a different path. In
/// particular an ordinary rename deletes the old file in the same commit.
/// Never extrapolate a prune or a closure from an alias.
pub(super) fn project(view: &mut Snapshot, git: &GitBinary, root: &Path) -> Result<(), String> {
    let plan = &view.binding.aliases;
    if plan.dirs.is_empty() && plan.blocked.is_empty() {
        return Ok(());
    }
    let paths: BTreeSet<_> = view
        .files
        .keys()
        .chain(&view.deleted)
        .chain(&view.held)
        .cloned()
        .collect();
    let mut candidates = BTreeMap::<String, Vec<String>>::new();
    let mut retired = BTreeSet::new();
    for path in &paths {
        let Some((dir, file)) = path.rsplit_once('/') else {
            continue;
        };
        let source = if let Some(rest) = path.strip_prefix("docs/InOutBox/") {
            let mut parts = rest.splitn(3, '/');
            let (Some(kind @ ("inbox" | "outbox" | "pact")), Some(peer), Some(_)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if plan.blocked.contains(&peer.to_lowercase()) {
                view.held.insert(path.clone());
                continue;
            }
            lane(kind, peer)
        } else {
            if !legacy_req(path) {
                view.held.insert(path.clone());
                continue;
            }
            dir.to_owned()
        };
        let Some(target) = plan.dirs.get(&source) else {
            continue;
        };
        let dest = format!("{target}{}", &path[source.len()..]);
        // Retire the old namespace even for an invalid proof. The caller
        // must never be able to address the old name as a second peer.
        retired.insert(path.clone());
        if marker(path) {
            if !view.deleted.contains(path) && !paths.contains(&dest) {
                view.held.insert(dest);
            }
            continue;
        }
        if plan
            .remote
            .contains(target.rsplit('/').next().unwrap_or_default())
            && crate::sync::peer_channels::remote_req_artifact(file)
        {
            continue;
        }
        candidates.entry(dest).or_default().push(path.clone());
    }
    let mut projected = BTreeMap::new();
    let mut addresses = BTreeMap::<String, BTreeSet<String>>::new();
    for path in paths.difference(&retired).chain(candidates.keys()) {
        addresses
            .entry(path.to_lowercase())
            .or_default()
            .insert(path.clone());
    }
    for (dest, sources) in &candidates {
        if view.deleted.contains(dest) || view.held.contains(dest) {
            continue;
        }
        let live: Vec<_> = sources
            .iter()
            .filter(|s| !view.deleted.contains(*s))
            .collect();
        if live.is_empty() {
            if !view.files.contains_key(dest) {
                view.held.insert(dest.clone());
            }
            continue;
        }
        let source = live[0];
        let key = dest.to_lowercase();
        let prefix = format!("{key}/");
        let obstructed = addresses[&key].len() > 1
            || key
                .match_indices('/')
                .any(|(i, _)| addresses.contains_key(&key[..i]))
            || addresses
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(p, _)| p.starts_with(&prefix));
        let conflict = live
            .iter()
            .any(|s| !view.files.contains_key(*s) || view.files.get(*s) != view.files.get(source));
        if obstructed || conflict || !safe(dest) {
            view.held.insert(dest.clone());
        } else if let Some(canonical) = view.files.get(dest) {
            if view.files.get(source) != Some(canonical) {
                view.held.insert(dest.clone());
            }
        } else if sources.len() != 1 {
            view.held.insert(dest.clone());
        } else {
            projected.insert(dest.clone(), source.clone());
        }
    }
    // An unresolved journal with no reachable file edit may be the only
    // trace of a deleted canonical file. Do not treat it as empty space.
    if !projected.is_empty() {
        let journals: Vec<_> = projected
            .keys()
            .flat_map(|p| edit_clocks::ledger_locations(p))
            .collect();
        for tip in view.tips.values().collect::<BTreeSet<_>>() {
            let present = ls_tree_with_modes(git, root, tip, &journals)?;
            for dest in projected.keys() {
                if edit_clocks::ledger_locations(dest).any(|p| present.contains_key(&p)) {
                    view.held.insert(dest.clone());
                }
            }
        }
    }
    for (dest, source) in &projected {
        // No mixing a verified old response with a separately published
        // body, even when both happen to have the same hash.
        if let Some((body, _)) = companion(dest) {
            if companion(source).is_none_or(|(old, _)| projected.get(&body) != Some(&old)) {
                view.held.insert(dest.clone());
                continue;
            }
        }
        if let (Some(bytes), Some(clock)) = (view.files.remove(source), view.clocks.remove(source))
        {
            view.files.insert(dest.clone(), bytes);
            view.clocks.insert(dest.clone(), clock);
        } else {
            view.held.insert(dest.clone());
        }
    }
    for path in retired {
        view.files.remove(&path);
        view.clocks.remove(&path);
        view.deleted.remove(&path);
        view.deleted_clocks.remove(&path);
        view.held.remove(&path);
    }
    view.projected = projected;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_directed_vertical_routes_own_legacy_directories() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        let app = db.create_project("app", None, "standard").unwrap().id;
        let ms = db.create_project("ms", None, "microservice").unwrap().id;
        db.connect_microservice(app, ms).unwrap();
        let repo = |project, name, role| {
            db.insert_local_repository(name, name, Some(project), Some(role))
                .unwrap()
        };
        let client = repo(app, "client", "admin_client");
        let parent = repo(app, "parent", "server");
        let service = repo(ms, "service", "server");
        let client_plan = Plan::read(&db, &client).unwrap();
        assert_eq!(
            client_plan.dirs["docs/backend-requirements"],
            lane("outbox", "parent")
        );
        let parent_plan = Plan::read(&db, &parent).unwrap();
        assert_eq!(
            parent_plan.dirs["docs/client-requirements/client"],
            lane("inbox", "client")
        );
        assert_eq!(
            parent_plan.dirs["docs/microservice-requirements/service"],
            lane("outbox", "service")
        );
        let service_plan = Plan::read(&db, &service).unwrap();
        assert_eq!(
            service_plan.dirs["docs/server-requirements/parent"],
            lane("inbox", "parent")
        );
        assert_eq!(service_plan.dirs.len(), 1);
        let other = repo(app, "second", "server");
        db.add_peer_link(parent.id, other.id).unwrap();
        assert!(!Plan::read(&db, &client)
            .unwrap()
            .dirs
            .contains_key("docs/backend-requirements"));
        assert!(!Plan::read(&db, &parent)
            .unwrap()
            .dirs
            .keys()
            .any(|p| p.contains("second")));
    }

    #[test]
    fn peer_chain_stops_at_reused_or_invalid_address() {
        let db = AppDb::new(PathBuf::from(":memory:")).unwrap();
        let id = db.create_project("app", None, "standard").unwrap().id;
        let repo = |name| {
            db.insert_local_repository(name, name, Some(id), Some("client"))
                .unwrap()
        };
        let host = repo("host");
        let peer = repo("old");
        db.add_peer_link(host.id, peer.id).unwrap();
        db.update_repo_description(peer.id, "mid").unwrap();
        db.update_repo_description(peer.id, "new").unwrap();
        let plan = Plan::read(&db, &host).unwrap();
        for kind in ["inbox", "outbox", "pact"] {
            assert_eq!(plan.dirs[&lane(kind, "old")], lane(kind, "new"));
        }
        db.add_peer_link(host.id, repo("OLD").id).unwrap();
        let plan = Plan::read(&db, &host).unwrap();
        assert!(!plan.dirs.contains_key(&lane("outbox", "old")));
        assert!(plan.blocked.contains("old"));
        assert_eq!(plan.dirs[&lane("outbox", "mid")], lane("outbox", "new"));
        for name in [
            "", ".", "..", "a/b", "a\\b", "[a]", "NUL", ".git", "a.", "a:",
        ] {
            assert!(!address(name), "{name}");
        }
    }
}
