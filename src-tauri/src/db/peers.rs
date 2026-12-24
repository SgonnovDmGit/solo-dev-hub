// T-000191 (v1.15.0): peer links for the InOutBox channel between equals
// (client<->client, server<->server, microservice<->microservice).
//
// **Every pair is explicit.** A first cut derived pairs automatically from a
// matching role inside one project; the owner rejected that on sight
// (2026-08-31), and the arithmetic says why — six test clients in one project
// derive twenty channels, and everyone ends up able to write to everyone.
// Connecting a peer is a decision, exactly as connecting a microservice is:
// you open the channels you actually need and no others.
//
// A pair is therefore one `peer_links` row and nothing else, and a same-project
// pair is declared exactly the way a cross-product one is.
//
// T-000201 (v1.16.1) adds the one thing that is *not* the owner's choice: the
// two sides must actually be equals. Which pairs to open stays a decision; that
// a client and a server are not peers is a fact about the channel. Nothing is
// ever inferred or auto-linked — the check only refuses a pair that could not
// have meant anything.

use super::*;

/// Normalise a symmetric pair so one logical link is exactly one row.
/// Mirrors the `CHECK (repo_a_id < repo_b_id)` constraint from migration v31.
fn normalize_pair(a: i64, b: i64) -> (i64, i64) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

/// The placeholder role. It says nothing about a repository's level, so it can
/// never establish equality with anything, including another `other`.
const UNPAIRABLE_ROLE: &str = "other";

/// T-000250: the horizontal role. A tool stands beside every declared level —
/// it pairs with any role in any kind of project (though never with `other`,
/// which declares no level to stand beside).
const HORIZONTAL_ROLE: &str = "tool";

/// T-000250: the level a role actually pairs at. A landing is a client-level
/// repository (owner's call, 2026-11-15): `landing` counts as `client` for the
/// role comparison — landing↔client and landing↔landing are equals in the
/// same kind of project.
fn equality_level(role: &str) -> &str {
    if role == "landing" {
        "client"
    } else {
        role
    }
}

impl AppDb {
    pub(crate) fn vertical_inoutbox_neighbors(&self, id: i64) -> SqlResult<Vec<Repository>> {
        let ids = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "SELECT DISTINCT other.id FROM repositories local JOIN repositories other
                   ON other.id != local.id
                 WHERE local.id = ?1 AND (
                   (local.project_id = other.project_id AND (
                     (local.role = 'server' AND other.role IN ('client','admin_client','test_client'))
                     OR (other.role = 'server' AND local.role IN ('client','admin_client','test_client'))
                   )) OR EXISTS (
                     SELECT 1 FROM project_microservices m JOIN projects p ON p.id = m.microservice_project_id
                     WHERE ((m.project_id = local.project_id AND m.microservice_project_id = other.project_id)
                        OR (m.project_id = other.project_id AND m.microservice_project_id = local.project_id))
                     AND local.role = other.role AND (local.role = 'server' OR (local.role = 'admin_client' AND p.project_type = 'codex'))
                   )
                 )",
            )?;
            let rows = stmt.query_map([id], |r| r.get::<_, i64>(0))?;
            rows.collect::<SqlResult<Vec<_>>>()?
        };
        ids.into_iter().map(|id| self.get_repository(id)).collect()
    }

    /// T-000201: are these two repositories actually equals?
    ///
    /// Equality is an exact role match plus a matching project type. Role alone
    /// is not enough: a server inside a microservice project answers to its
    /// parent servers, so it is not the equal of a server that heads an ordinary
    /// product, even though both are spelled `server`. Role families are not
    /// collapsed either — an admin client and an ordinary client solve different
    /// problems, and an exchange between them is vertical in nature.
    ///
    /// T-000250: two exceptions ride on top. A `tool` is horizontal — it pairs
    /// with any role in any kind of project. And a `landing` compares at the
    /// `client` level, not at its own spelling (`equality_level`).
    ///
    /// Returns the reason as an `Err` so both the guard and the dialog can show
    /// the same explanation instead of silently hiding a choice.
    fn check_peers_are_equal(conn: &Connection, a_id: i64, b_id: i64) -> Result<(), String> {
        if a_id == b_id {
            return Err("A repository cannot be its own peer".to_string());
        }
        let facts = |id| -> Result<(Option<String>, Option<String>), String> {
            conn.query_row(
                "SELECT r.role, p.project_type FROM repositories r LEFT JOIN projects p
                    ON p.id = r.project_id WHERE r.id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| e.to_string())
        };
        let (ra, ta) = facts(a_id)?;
        let (rb, tb) = facts(b_id)?;
        let ra = ra.as_deref().unwrap_or("");
        let rb = rb.as_deref().unwrap_or("");
        if (ra == CENTER && ta.as_deref() == Some(CENTER))
            || (rb == CENTER && tb.as_deref() == Some(CENTER))
        {
            return Ok(());
        }
        if ra.is_empty() || rb.is_empty() {
            return Err("Both peers need a role before they can be linked".to_string());
        }
        if ra == UNPAIRABLE_ROLE || rb == UNPAIRABLE_ROLE {
            return Err(
                "Role `other` cannot be paired: it says nothing about a repository's level"
                    .to_string(),
            );
        }
        if ra == HORIZONTAL_ROLE || rb == HORIZONTAL_ROLE {
            return Ok(());
        }
        let ea = equality_level(ra);
        let eb = equality_level(rb);
        if ea != eb {
            return Err(format!(
                "Peers must share a role, and these do not: `{}` and `{}`",
                ra, rb
            ));
        }
        let (Some(ta), Some(tb)) = (ta, tb) else {
            return Err(
                "Both peers must belong to a project — an unassigned repository has no level"
                    .into(),
            );
        };
        if ta != tb {
            return Err(format!(
                "Peers must sit in the same kind of project, and these do not: `{}` and `{}`",
                ta, tb
            ));
        }
        Ok(())
    }

    /// Declare two repositories to be peers. Symmetric — argument order is
    /// irrelevant, the pair is normalised before insert. Idempotent: linking an
    /// already-linked pair is a no-op, not an error.
    pub fn add_peer_link(&self, repo_a_id: i64, repo_b_id: i64) -> Result<(), String> {
        // T-000201: enforced in the store, not only in the dialog. A UI filter
        // is a convenience that can be bypassed; the contract has to hold here.
        let (a, b) = normalize_pair(repo_a_id, repo_b_id);
        let conn = self.conn.lock().unwrap();
        Self::check_peers_are_equal(&conn, repo_a_id, repo_b_id)?;
        conn.execute(
            "INSERT OR IGNORE INTO peer_links (repo_a_id, repo_b_id, created_at)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![a, b, utc_now_rfc3339()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Drop an explicit peer link. Symmetric, and a no-op when the pair was
    /// never linked. Does not touch files: unlinking stops future syncing of
    /// the channel, it never deletes what has already been exchanged.
    pub fn remove_peer_link(&self, repo_a_id: i64, repo_b_id: i64) -> SqlResult<()> {
        let (a, b) = normalize_pair(repo_a_id, repo_b_id);
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        if tx.execute(
            "DELETE FROM peer_links WHERE repo_a_id = ?1 AND repo_b_id = ?2",
            rusqlite::params![a, b],
        )? != 0
        {
            tx.execute(
                "DELETE FROM settings WHERE key = ?1 OR key GLOB ?2 OR key GLOB ?3
                    OR key GLOB ?4 OR key GLOB ?5 OR key GLOB ?6 OR key GLOB ?7",
                [
                    format!("inoutbox_peers/v1/{a}/{b}"),
                    format!("inoutbox_reply/v1/{a}/{b}/*"),
                    format!("inoutbox_reply/v1/{b}/{a}/*"),
                    format!("inoutbox_pair/v1/{a}/{b}/*"),
                    format!("inoutbox_pair/v1/{b}/{a}/*"),
                    format!("inoutbox_replica/{a}/{b}/*"),
                    format!("inoutbox_replica/{b}/{a}/*"),
                ],
            )?;
        }
        tx.commit()
    }

    /// All explicit links, newest first.
    pub fn list_peer_links(&self) -> SqlResult<Vec<PeerLink>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, repo_a_id, repo_b_id, created_at FROM peer_links
             ORDER BY created_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(PeerLink {
                id: row.get(0)?,
                repo_a_id: row.get(1)?,
                repo_b_id: row.get(2)?,
                created_at: row.get(3)?,
            })
        })?;
        rows.collect()
    }

    /// Ids of repositories explicitly linked to `repo_id`. Reads both columns
    /// because the pair is stored normalised, not per-direction.
    pub fn explicit_peers_of_repo(&self, repo_id: i64) -> SqlResult<Vec<i64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT CASE WHEN repo_a_id = ?1 THEN repo_b_id ELSE repo_a_id END
             FROM peer_links WHERE repo_a_id = ?1 OR repo_b_id = ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![repo_id], |row| row.get(0))?;
        rows.collect()
    }

    /// Every peer of `repo_id`, ordered by repo id so a sync pass is
    /// deterministic. Explicit links are the only source — nothing is inferred.
    pub fn peers_of_repo(&self, repo_id: i64) -> SqlResult<Vec<Repository>> {
        let mut out: Vec<Repository> = Vec::new();
        for id in self.explicit_peers_of_repo(repo_id)? {
            // A link whose target row is gone is skipped rather than failing the
            // whole resolve — FK CASCADE normally prevents this.
            if let Ok(repo) = self.get_repository(id) {
                out.push(repo);
            }
        }
        out.sort_by_key(|r| r.id);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_db() -> AppDb {
        AppDb::new(PathBuf::from(":memory:")).unwrap()
    }

    fn repo(db: &AppDb, path: &str, name: &str, project: Option<i64>, role: Option<&str>) -> i64 {
        db.insert_local_repository(path, name, project, role)
            .unwrap()
            .id
    }

    /// A pair that satisfies the T-000201 equality rule: same role, same kind
    /// of project. Most of these tests are about linking mechanics, not about
    /// equality, so they start from a valid pair.
    fn equal_pair(db: &AppDb) -> (i64, i64) {
        let p = db.create_project("P", None, "standard").unwrap();
        let a = repo(db, "/tmp/a", "a", Some(p.id), Some("server"));
        let b = repo(db, "/tmp/b", "b", Some(p.id), Some("server"));
        (a, b)
    }

    #[test]
    fn peer_link_is_symmetric_and_normalised() {
        let db = make_db();
        let (a, b) = equal_pair(&db);

        // Linked in the "wrong" order — must still normalise to one row.
        db.add_peer_link(b, a).unwrap();
        db.add_peer_link(a, b).unwrap(); // idempotent
        let links = db.list_peer_links().unwrap();
        assert_eq!(links.len(), 1);
        assert!(links[0].repo_a_id < links[0].repo_b_id);

        assert_eq!(db.explicit_peers_of_repo(a).unwrap(), vec![b]);
        assert_eq!(db.explicit_peers_of_repo(b).unwrap(), vec![a]);

        db.remove_peer_link(b, a).unwrap();
        assert!(db.list_peer_links().unwrap().is_empty());
    }

    #[test]
    fn self_link_is_rejected() {
        let db = make_db();
        let a = repo(&db, "/tmp/a", "a", None, None);
        assert!(db.add_peer_link(a, a).is_err());
    }

    #[test]
    fn nothing_is_inferred_from_a_matching_role() {
        // Two clients in one project are NOT peers until the owner says so.
        // Without this, six test clients in one project would open twenty
        // channels nobody asked for.
        let db = make_db();
        let p = db.create_project("P", None, "standard").unwrap();
        let a = repo(&db, "/tmp/c1", "c1", Some(p.id), Some("client"));
        let b = repo(&db, "/tmp/c2", "c2", Some(p.id), Some("client"));
        assert!(db.peers_of_repo(a).unwrap().is_empty());

        db.add_peer_link(a, b).unwrap();
        let peers = db.peers_of_repo(a).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].id, b);
    }

    #[test]
    fn explicit_link_pairs_across_projects() {
        let db = make_db();
        let p1 = db.create_project("P1", None, "standard").unwrap();
        let p2 = db.create_project("P2", None, "standard").unwrap();
        let s1 = repo(&db, "/tmp/s1", "s1", Some(p1.id), Some("server"));
        let s2 = repo(&db, "/tmp/s2", "s2", Some(p2.id), Some("server"));
        assert!(db.peers_of_repo(s1).unwrap().is_empty());

        db.add_peer_link(s1, s2).unwrap();
        let peers = db.peers_of_repo(s1).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].id, s2);
    }

    #[test]
    fn a_link_is_listed_from_both_ends_exactly_once() {
        let db = make_db();
        let p = db.create_project("P", None, "standard").unwrap();
        let a = repo(&db, "/tmp/s1", "s1", Some(p.id), Some("server"));
        let b = repo(&db, "/tmp/s2", "s2", Some(p.id), Some("server"));
        db.add_peer_link(a, b).unwrap();
        assert_eq!(db.peers_of_repo(a).unwrap().len(), 1);
        assert_eq!(db.peers_of_repo(b).unwrap().len(), 1);
    }

    #[test]
    fn deleting_a_repo_cascades_its_links() {
        let db = make_db();
        let (a, b) = equal_pair(&db);
        db.add_peer_link(a, b).unwrap();
        db.delete_repository(a).unwrap();
        assert!(db.list_peer_links().unwrap().is_empty());
    }

    // ── T-000201: only equals can be linked ──────────────────────────────────

    #[test]
    fn a_client_and_a_server_are_not_peers() {
        let db = make_db();
        let p = db.create_project("P", None, "standard").unwrap();
        let c = repo(&db, "/tmp/c", "c", Some(p.id), Some("client"));
        let s = repo(&db, "/tmp/s", "s", Some(p.id), Some("server"));
        let err = db.add_peer_link(c, s).unwrap_err();
        assert!(err.contains("share a role"), "unhelpful message: {}", err);
        assert!(db.list_peer_links().unwrap().is_empty());
    }

    #[test]
    fn an_admin_client_is_not_the_equal_of_a_plain_client() {
        // Owner's call, 2026-09-02: role families are not collapsed. An admin
        // client and an ordinary client solve different problems, so an
        // exchange between them is vertical in nature, not peer-to-peer.
        let db = make_db();
        let p = db.create_project("P", None, "standard").unwrap();
        let a = repo(&db, "/tmp/ac", "ac", Some(p.id), Some("admin_client"));
        let c = repo(&db, "/tmp/c", "c", Some(p.id), Some("client"));
        assert!(db.add_peer_link(a, c).is_err());
        // …but two admin clients are equals.
        let a2 = repo(&db, "/tmp/ac2", "ac2", Some(p.id), Some("admin_client"));
        db.add_peer_link(a, a2).unwrap();
    }

    #[test]
    fn the_placeholder_role_cannot_be_paired() {
        let db = make_db();
        let p = db.create_project("P", None, "standard").unwrap();
        let a = repo(&db, "/tmp/o1", "o1", Some(p.id), Some("other"));
        let b = repo(&db, "/tmp/o2", "o2", Some(p.id), Some("other"));
        // Matching literally, yet `other` states no level — so not even two of
        // them are equals.
        assert!(db.add_peer_link(a, b).is_err());
    }

    #[test]
    fn a_microservice_server_is_not_the_equal_of_an_ordinary_server() {
        // Same role spelling, different standing: a microservice's server
        // answers to its parent servers, so the two are not on one level.
        let db = make_db();
        let std_p = db.create_project("Product", None, "standard").unwrap();
        let ms_p = db.create_project("MS", None, "microservice").unwrap();
        let s1 = repo(&db, "/tmp/s1", "s1", Some(std_p.id), Some("server"));
        let s2 = repo(&db, "/tmp/s2", "s2", Some(ms_p.id), Some("server"));
        let err = db.add_peer_link(s1, s2).unwrap_err();
        assert!(
            err.contains("same kind of project"),
            "unhelpful message: {}",
            err
        );
    }

    #[test]
    fn two_microservice_servers_are_peers() {
        let db = make_db();
        let m1 = db.create_project("MS1", None, "microservice").unwrap();
        let m2 = db.create_project("MS2", None, "microservice").unwrap();
        let s1 = repo(&db, "/tmp/m1", "m1", Some(m1.id), Some("server"));
        let s2 = repo(&db, "/tmp/m2", "m2", Some(m2.id), Some("server"));
        db.add_peer_link(s1, s2).unwrap();
        assert_eq!(db.peers_of_repo(s1).unwrap().len(), 1);
    }

    #[test]
    fn a_repo_without_a_role_or_project_cannot_be_paired() {
        let db = make_db();
        let p = db.create_project("P", None, "standard").unwrap();
        let assigned = repo(&db, "/tmp/s", "s", Some(p.id), Some("server"));
        let roleless = repo(&db, "/tmp/n", "n", Some(p.id), None);
        assert!(db.add_peer_link(assigned, roleless).is_err());

        let orphan = repo(&db, "/tmp/orphan", "orphan", None, Some("server"));
        let err = db.add_peer_link(assigned, orphan).unwrap_err();
        assert!(err.contains("belong to a project"), "message: {}", err);
    }

    #[test]
    fn an_existing_link_survives_a_later_role_change() {
        // The guard runs on linking, never retroactively: revalidating stored
        // pairs would one day sever a live exchange without being asked to.
        let db = make_db();
        let (a, b) = equal_pair(&db);
        db.add_peer_link(a, b).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE repositories SET role = 'client' WHERE id = ?1",
                rusqlite::params![b],
            )
            .unwrap();
        }
        assert_eq!(db.peers_of_repo(a).unwrap().len(), 1);
        assert_eq!(db.list_peer_links().unwrap().len(), 1);
    }

    // ── T-000250: `tool` is horizontal, `landing` is client-level ────────────

    #[test]
    fn a_tool_pairs_with_any_role_in_any_project_kind() {
        let db = make_db();
        let std_p = db.create_project("Product", None, "standard").unwrap();
        let ms_p = db.create_project("MS", None, "microservice").unwrap();
        let tool = repo(&db, "/tmp/tool", "tool", Some(std_p.id), Some("tool"));
        for role in ["server", "client", "test_client", "admin_client", "landing"] {
            let r = repo(
                &db,
                &format!("/tmp/{role}"),
                role,
                Some(std_p.id),
                Some(role),
            );
            db.add_peer_link(tool, r).unwrap();
        }
        // …and across project kinds: a tool beside a microservice's server.
        let ms = repo(&db, "/tmp/ms-srv", "ms-srv", Some(ms_p.id), Some("server"));
        db.add_peer_link(tool, ms).unwrap();
        assert_eq!(db.peers_of_repo(tool).unwrap().len(), 6);
    }

    #[test]
    fn a_tool_still_cannot_pair_with_other_or_the_roleless() {
        // `other` declares no level — a horizontal role stands beside declared
        // levels, it does not invent one for its peer.
        let db = make_db();
        let p = db.create_project("P", None, "standard").unwrap();
        let tool = repo(&db, "/tmp/tool", "tool", Some(p.id), Some("tool"));
        let other = repo(&db, "/tmp/o", "o", Some(p.id), Some("other"));
        assert!(db.add_peer_link(tool, other).is_err());
        let roleless = repo(&db, "/tmp/n", "n", Some(p.id), None);
        assert!(db.add_peer_link(tool, roleless).is_err());
    }

    #[test]
    fn a_landing_is_the_equal_of_a_client() {
        // Owner's call, 2026-11-15: `landing` counts at the `client` level.
        let db = make_db();
        let p = db.create_project("P", None, "standard").unwrap();
        let landing = repo(&db, "/tmp/l", "l", Some(p.id), Some("landing"));
        let client = repo(&db, "/tmp/c", "c", Some(p.id), Some("client"));
        db.add_peer_link(landing, client).unwrap();
        let l2 = repo(&db, "/tmp/l2", "l2", Some(p.id), Some("landing"));
        db.add_peer_link(landing, l2).unwrap(); // landing↔landing too
        assert_eq!(db.peers_of_repo(landing).unwrap().len(), 2);
    }

    #[test]
    fn a_landing_is_not_the_equal_of_other_client_family_or_kinds() {
        // Client-level means exactly `client`: not admin_client, not a server,
        // and not a client in another kind of project.
        let db = make_db();
        let p = db.create_project("P", None, "standard").unwrap();
        let ms_p = db.create_project("MS", None, "microservice").unwrap();
        let landing = repo(&db, "/tmp/l", "l", Some(p.id), Some("landing"));
        let admin = repo(&db, "/tmp/ac", "ac", Some(p.id), Some("admin_client"));
        assert!(db.add_peer_link(landing, admin).is_err());
        let server = repo(&db, "/tmp/s", "s", Some(p.id), Some("server"));
        assert!(db.add_peer_link(landing, server).is_err());
        let ms_client = repo(&db, "/tmp/mc", "mc", Some(ms_p.id), Some("client"));
        assert!(db.add_peer_link(landing, ms_client).is_err());
    }
}
