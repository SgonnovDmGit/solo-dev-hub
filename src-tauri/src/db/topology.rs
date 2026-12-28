//! Installation-local anchor bindings and last verified graph snapshots.
use super::AppDb;
use crate::models::Repository;
use crate::sync::shared_structure::{AdminVerified, ADMIN_VERIFIED_SETTING};
#[cfg(test)]
use crate::sync::topology::ProjectionView;
use crate::sync::topology::{Identity, Pointer, VerifiedAnchor};
use rusqlite::{params, Connection, OptionalExtension, Result, Row};
use uuid::Uuid;

fn identity(row: &Row<'_>, offset: usize) -> Result<Identity> {
    let uuid: String = row.get(offset + 1)?;
    Ok(Identity {
        owner: row.get(offset)?,
        pointer: Pointer {
            format: 1,
            project_uuid: Uuid::parse_str(&uuid).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    offset + 1,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })?,
            anchor: row.get(offset + 2)?,
            dev_ref: row.get(offset + 3)?,
        },
    })
}

impl AppDb {
    pub(super) fn move_center_anchor(
        conn: &rusqlite::Connection,
        source: i64,
        target: i64,
        repo_id: i64,
    ) -> Result<()> {
        let binding = conn.query_row(
            "SELECT a.anchor, r.github_name, r.shared_mode, r.shared_role,
                    EXISTS(SELECT 1 FROM repositories s WHERE s.project_id = ?1 AND s.id != r.id AND s.shared_mode = 1)
             FROM shared_topology_anchors a JOIN repositories r ON r.id = ?2
             WHERE a.project_id = ?1",
            rusqlite::params![source, repo_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, bool>(2)?,
                r.get::<_, Option<String>>(3)?, r.get::<_, bool>(4)?)),
        ).optional()?;
        let Some((anchor, github, shared, role, has_siblings)) = binding else {
            return Ok(());
        };
        let is_anchor = github.is_some_and(|name| name.eq_ignore_ascii_case(&anchor));
        if !shared && !is_anchor && role.is_none() {
            return Ok(());
        }
        if !is_anchor || !shared || role.as_deref() != Some("main") || has_siblings {
            // Keep the existing publication and binding intact until the
            // multi-ref split can be completed by the verified owner.
            return Err(super::projects::center_error(
                "center.topology_split_required",
            ));
        }
        conn.execute(
            "UPDATE shared_topology_anchors SET project_id = ?2 WHERE project_id = ?1",
            [source, target],
        )?;
        Ok(())
    }

    pub fn topology_owner_binding(&self, project_id: i64) -> Result<Option<Identity>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT owner, project_uuid, anchor, dev_ref
             FROM shared_topology_anchors WHERE project_id = ?1",
                [project_id],
                |row| identity(row, 0),
            )
            .optional()
    }

    pub fn pin_topology_owner(&self, project_id: i64, id: &Identity) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO shared_topology_anchors(project_id, owner, project_uuid, anchor, dev_ref)
             VALUES (?1,?2,?3,?4,?5)",
            params![
                project_id,
                id.owner,
                id.pointer.project_uuid.to_string(),
                id.pointer.anchor,
                id.pointer.dev_ref
            ],
        )?;
        Ok(())
    }

    pub fn topology_source_identity(&self, repo_id: i64) -> Result<Option<Identity>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT p.owner, p.project_uuid, p.anchor, p.dev_ref
             FROM shared_topology_sources s JOIN shared_topology_projections p
             USING (owner, project_uuid) WHERE s.repo_id = ?1",
                [repo_id],
                |row| identity(row, 0),
            )
            .optional()
    }

    pub fn mark_topology_unavailable(&self, repo_id: i64, reason: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE shared_topology_sources SET unavailable_reason = ?2 WHERE repo_id = ?1",
            params![repo_id, reason],
        )?;
        Ok(())
    }

    pub fn mark_topology_stale_at_startup(&self) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE shared_topology_sources SET unavailable_reason = 'awaiting source verification'
             WHERE unavailable_reason IS NULL",
            [],
        )?;
        Ok(())
    }

    pub fn mark_topology_admin_revoked(&self, repo: &str, login: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE shared_topology_sources AS s SET unavailable_reason = 'owner administrator verification was revoked'
             WHERE s.owner = lower(?2) AND (
                 EXISTS (SELECT 1 FROM shared_topology_projections p WHERE
                    p.owner = s.owner AND p.project_uuid = s.project_uuid AND p.anchor = lower(?1))
                 OR EXISTS (SELECT 1 FROM repositories r WHERE r.id = s.repo_id AND
                    lower(r.github_name) = lower(?1)))",
            params![repo, login],
        )?;
        Ok(())
    }

    pub(crate) fn save_topology_projection(
        &self,
        repo: &Repository,
        login: &str,
        source_revision: &str,
        anchor: &VerifiedAnchor,
        admins: &AdminVerified,
    ) -> Result<bool> {
        let repo_id = repo.id;
        let source_repo = repo
            .github_name
            .as_deref()
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?
            .to_ascii_lowercase();
        let payload = serde_json::to_string(&anchor.payload)
            .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
        let id = &anchor.identity;
        let uuid = id.pointer.project_uuid.to_string();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let current_admins: Option<String> = tx
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [ADMIN_VERIFIED_SETTING],
                |r| r.get(0),
            )
            .optional()?;
        let current = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM repositories WHERE id=?1 AND github_name=?2
                AND local_path=?3 AND github_id IS ?4 AND shared_mode=0
                AND project_id IS ?5 AND role IS ?6)
             AND (SELECT trim(value) FROM settings WHERE key='github_login') IS ?7",
            params![
                repo.id,
                repo.github_name,
                repo.local_path,
                repo.github_id,
                repo.project_id,
                repo.role,
                login
            ],
            |row| row.get::<_, bool>(0),
        )?;
        if !current || AdminVerified::parse(current_admins.as_deref()) != *admins {
            return Err(rusqlite::Error::InvalidParameterName(
                "source or account changed during projection read".into(),
            ));
        }
        // Across source repos, competing anchors for an identical owner/UUID
        // are not last-writer-wins. Only a verified two-sided transition may
        // replace a different anchor in this row.
        let old = tx
            .query_row(
                "SELECT owner, project_uuid, anchor, dev_ref FROM shared_topology_projections
             WHERE owner = ?1 AND project_uuid = ?2",
                params![id.owner, uuid],
                |row| identity(row, 0),
            )
            .optional()?;
        if let Some(old) = old.filter(|old| old != id) {
            if !anchor
                .payload
                .handover
                .as_ref()
                .is_some_and(|h| h.from == old && h.to == *id)
            {
                return Err(rusqlite::Error::InvalidParameterName(
                    "conflicting anchor for a previously verified project".into(),
                ));
            }
        }
        tx.execute(
            "INSERT INTO shared_topology_projections
                (owner,project_uuid,anchor,dev_ref,anchor_revision,payload_json)
              VALUES (?1,?2,?3,?4,?5,?6)
              ON CONFLICT(owner,project_uuid) DO UPDATE SET anchor=excluded.anchor,
                dev_ref=excluded.dev_ref, anchor_revision=excluded.anchor_revision,
                payload_json=excluded.payload_json",
            params![
                id.owner,
                uuid,
                id.pointer.anchor,
                id.pointer.dev_ref,
                anchor.revision,
                payload
            ],
        )?;
        tx.execute(
            "INSERT INTO shared_topology_sources(repo_id,source_repo,owner,project_uuid,source_revision)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(repo_id) DO UPDATE SET owner=excluded.owner,
               project_uuid=excluded.project_uuid, source_repo=excluded.source_repo,
               source_revision=excluded.source_revision,
               unavailable_reason=NULL",
            params![repo_id, source_repo, id.owner, uuid, source_revision],
        )?;
        let assigned = repo.project_id.is_none()
            && Self::bind_verified_contributor_project(&tx, repo, &source_repo, anchor)?;
        tx.commit()?;
        Ok(assigned)
    }

    fn bind_verified_contributor_project(
        conn: &Connection,
        repo: &Repository,
        github: &str,
        anchor: &VerifiedAnchor,
    ) -> Result<bool> {
        let graph = &anchor.payload;
        let owner = &anchor.identity.owner;
        let uuid = graph.project_uuid.to_string();
        let Some(part) = graph.parts.iter().find(|p| p.github == github) else {
            return Ok(false);
        };
        let role = part.role.as_str();
        if repo.role.as_deref().is_some_and(|old| old != role)
            || (graph.project_type == "codex" && !matches!(role, "server" | "admin_client"))
        {
            return Ok(false);
        }
        let binding: Option<i64> = conn.query_row(
            "SELECT project_id FROM shared_contributor_projects WHERE owner=?1 AND project_uuid=?2",
            params![owner, uuid], |row| row.get(0),
        ).optional()?;
        let project = if let Some(pid) = binding {
            // Local edits win. A conflict must not invalidate the read-only projection.
            if super::projects::project_type(conn, pid)? != graph.project_type
                || (graph.project_type == "codex"
                    && Self::check_codex_repo_slot(conn, pid, Some(role), repo.id).is_err())
                || (matches!(role, "server" | "center")
                    && conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM repositories WHERE project_id=?1
                        AND (role=?2 OR ?2='center'))",
                        params![pid, role],
                        |row| row.get::<_, bool>(0),
                    )?)
            {
                return Ok(false);
            }
            pid
        } else {
            let taken = |name: &str| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM projects WHERE name=?1 COLLATE NOCASE)",
                    [name],
                    |row| row.get::<_, bool>(0),
                )
            };
            let mut name = graph.name.clone();
            if taken(&name)? {
                name = format!("{} ({owner})", graph.name);
                if taken(&name)? {
                    name = format!("{} ({owner}, {uuid})", graph.name);
                    if taken(&name)? {
                        return Ok(false);
                    }
                }
            }
            conn.execute(
                "INSERT INTO projects(name,project_type,sort_order)
                 VALUES (?1,?2,(SELECT COALESCE(MIN(sort_order),0)-10 FROM projects))",
                params![name, graph.project_type],
            )?;
            let pid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO shared_contributor_projects(owner,project_uuid,project_id)
                 VALUES (?1,?2,?3)",
                params![owner, uuid, pid],
            )?;
            pid
        };
        conn.execute(
            "UPDATE repositories SET project_id=?1, role=?2, updated_at=CURRENT_TIMESTAMP,
             sort_order=(SELECT COALESCE(MAX(sort_order),0)+10 FROM repositories WHERE project_id=?1)
             WHERE id=?3 AND project_id IS NULL",
            params![project, role, repo.id],
        )?;
        Ok(true)
    }

    pub(crate) fn verified_contributor_assignment(&self, repo: i64, project: i64) -> Result<bool> {
        self.conn.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM shared_topology_sources s
             JOIN shared_contributor_projects c USING (owner, project_uuid)
             JOIN repositories r ON r.id=s.repo_id AND r.project_id=c.project_id
             WHERE s.repo_id=?1 AND c.project_id=?2 AND s.unavailable_reason IS NULL
               AND s.source_repo=lower(r.github_name))",
            params![repo, project],
            |row| row.get(0),
        )
    }

    /// The stored snapshot is for display, not evidence that a remote is
    /// available now. Source/role labels are resolved without enrolling clones.
    #[cfg(test)]
    pub fn list_topology_views(
        &self,
        project_id: Option<i64>,
        repo_id: Option<i64>,
    ) -> Result<Vec<ProjectionView>> {
        let conn = self.conn.lock().unwrap();
        let mut query = conn.prepare(
            "SELECT p.owner, p.project_uuid, p.anchor, p.dev_ref, p.anchor_revision,
                    s.source_revision,
                    CASE WHEN lower(COALESCE(r.github_name,'')) != s.source_repo
                            OR COALESCE(r.local_path,'') = '' THEN 'source registration changed'
                         ELSE s.unavailable_reason END,
                    s.source_repo, p.payload_json
             FROM shared_topology_sources s
             JOIN shared_topology_projections p USING (owner, project_uuid)
             JOIN repositories r ON r.id = s.repo_id
             WHERE (?1 IS NOT NULL AND r.project_id = ?1) OR (?2 IS NOT NULL AND r.id = ?2)
             ORDER BY p.owner, p.project_uuid, r.github_name",
        )?;
        let rows = query.query_map(params![project_id, repo_id], |row| {
            let source_repo: String = row.get(7)?;
            let body: String = row.get(8)?;
            let payload: crate::sync::topology::Payload =
                serde_json::from_str(&body).map_err(|err| {
                    rusqlite::Error::FromSqlConversionFailure(
                        8,
                        rusqlite::types::Type::Text,
                        Box::new(err),
                    )
                })?;
            let source_role = payload
                .parts
                .iter()
                .find(|part| part.github.eq_ignore_ascii_case(&source_repo))
                .map(|part| part.role.clone());
            let microservices = if source_role.as_deref() == Some("server") {
                payload
                    .connections
                    .into_iter()
                    .filter(|edge| edge.server.eq_ignore_ascii_case(&source_repo))
                    .collect()
            } else {
                Vec::new()
            };
            Ok(ProjectionView {
                identity: identity(row, 0)?,
                anchor_revision: row.get(4)?,
                source_revision: row.get(5)?,
                unavailable_reason: row.get(6)?,
                source_repo,
                source_role,
                display_name: payload.name,
                parts: payload.parts,
                microservices,
            })
        })?;
        rows.collect()
    }
}
